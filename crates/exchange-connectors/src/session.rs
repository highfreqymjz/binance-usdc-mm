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
    economic_candidates: std::cell::Cell<u64>,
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
    /// Hash of the signed rate response verified for this session only.
    pub(crate) commission_hash: Option<String>,
    /// The bound fee schedule expired during this run
    /// (`expire_fee_schedule`): no quote is decided again until a restart.
    fee_schedule_expired: Option<String>,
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
/// A replayed cash row can carry native attribution without changing book cash.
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
            economic_candidates: std::cell::Cell::new(0),
            decisions_chosen: std::cell::Cell::new(0),
            decisions_unknown: std::cell::Cell::new(0),
            decision_refusals: std::cell::Cell::new(0),
            blocked_reviews: std::cell::Cell::new(0),
            clear_shutdown_on_reconcile: false,
            clear_clock_halt_on_reconcile: false,
            clear_watchdog_halt_on_reconcile: false,
            commission_hash: None,
            fee_schedule_expired: None,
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

    /// Live nonbaseline economic candidates evaluated by Trader this session.
    pub fn economic_candidates(&self) -> u64 {
        self.economic_candidates.get()
    }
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
        self.observe_model(engine, trigger.as_ref(), now_ns, true)?;
        self.refresh_health(engine, now_ns)
    }

    /// Run after the ingress handler has paired private balance evidence.
    /// Use the single existing worker. While it is busy, the latest state
    /// supersedes intermediate cuts without adding jobs to its inbox.
    pub(crate) fn review_working_orders(&mut self, engine: &mut Engine) -> Result<bool> {
        let Some(source) = self.pending_review_source.as_ref() else { return Ok(false) };
        let private = source.name.starts_with("private/");
        let market = source.name.starts_with("public/");
        if !private && !market { return Ok(false); }
        // Public bursts coalesce while the single worker is busy. The
        // end-of-drain poll consumes the newest cut. Never postpone a fill
        // or a crossed-order check behind public valuation.
        let protect = private || (engine.state().active_orders().len() != 0
            && matches!(source.name.as_str(), "public/bookTicker" | "public/depth"));
        if !protect && self.decision_worker.0.borrow().as_ref()
            .is_some_and(|worker| worker.submitted_ns.is_some()) {
            return Ok(false);
        }
        let at = engine.state().clock_ns;
        let ttl = match self.model.as_ref() {
            Some(config) => Self::cancel_ttl_ns(engine, config)?,
            None => engine.state().config.safety_policy.health_ttl_ms.checked_mul(1_000_000)
                .ok_or("health ttl overflow")?,
        };
        if protect { engine.prepare_crossed_cancels(ttl, at)?; }
        self.tick_model(engine, at)?;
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

    /// The decision at this cut (final design §9, §14.2, §14.3): protection
    /// first, then the controller when a review is due. The decision is a
    /// journaled record; a refusal is a note, never a fabricated action.
    fn observe_model(
        &self,
        engine: &mut Engine,
        source: Option<&ReviewSource>,
        now_ns: u64,
        evaluate_economics: bool,
    ) -> Result<()> {
        let trigger = source.map(|source| source.name.as_str());
        let ingress_receive_ns = source.and_then(|source| source.ingress_receive_ns);
        // A turn that does not reach a due review (a blocker, no review due)
        // ends the wait measured for the next decision.
        let due_before = if evaluate_economics {
            self.next_review_ns.set(None);
            self.decision_due_ns.take()
        } else { None };
        // A recovery wait may suppress all economic reviews. Its timer
        // must never extend a resting-only exposure proof.
        let has_prefix = self.retained.borrow().is_some();
        if has_prefix {
            let state = engine.state();
            if state.active_orders().len() == 0 || state.health.is_some() {
                self.retained.borrow_mut().take();
            } else if let Err(reason) = self.resting_risk(state, now_ns) {
                let config = self.model.as_ref().ok_or("missing protection configuration")?;
                let ttl = Self::cancel_ttl_ns(engine, config)?;
                engine.prepare_protective_cancels(ttl, now_ns, reason)?;
                return Ok(());
            }
        }
        let Some(config) = &self.model else {
            if evaluate_economics {
                self.record_statistical_unknown(engine, trigger, now_ns, "Unknown: model lifecycle is unavailable");
            }
            return Ok(());
        };
        if engine.state().model.is_none() {
            // A missing estimator cannot justify leaving an inherited
            // resting order unmanaged. Core still resolves UNKNOWN first.
            if engine.state().active_orders().len() != 0 {
                let ttl = Self::cancel_ttl_ns(engine, config)?;
                engine.prepare_protective_cancels(ttl, now_ns, "missing installed model".into())?;
            }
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
            engine.prepare_protective_cancels(cancel_ttl_ns, now_ns, reason.to_owned())?;
            return Ok(());
        }
        if !state.authority_faults.is_empty() {
            if evaluate_economics {
                self.record_statistical_unknown(engine, trigger, now_ns,
                    &format!("Unknown: authority facts unavailable: {:?}", state.authority_faults));
            }
            engine.prepare_protective_cancels(cancel_ttl_ns, now_ns, "authority facts unavailable".into())?;
            return Ok(());
        }
        // Authority faults require protection even without a control snapshot.
        let unavailable = match state.control.as_ref() {
            None => Some("Unknown: no applicable economic control snapshot"),
            Some(control) if evaluate_economics && !control.covers(now_ns) =>
                Some("Unknown: local operating publication expired or not yet active"),
            Some(_) => None,
        };
        if !evaluate_economics || unavailable.is_some() {
            if evaluate_economics && let Some(reason) = unavailable {
                self.record_statistical_unknown(engine, trigger, now_ns, reason);
            }
            if state.active_orders().len() != 0
                && let Err(risk_error) = self.resting_risk(state, now_ns)
            {
                engine.prepare_protective_cancels(cancel_ttl_ns, now_ns, risk_error)?;
            }
            return Ok(());
        }
        if !self.review_due(engine, trigger, now_ns)? { return Ok(()); }
        self.economic_blocker.borrow_mut().take();
        crate::stage_marks::stamp(crate::stage_marks::Mark::Observe);
        let due_ns = due_before.unwrap_or(now_ns);
        self.decision_due_ns.set(Some(due_ns));
        let sequence = engine.state().sequence;
        // The economic search runs on a worker thread over an immutable state
        // snapshot; the event thread only submits a due review and applies a
        // finished record through the ordinary Decision event, which binds
        // the cut it was evaluated at (`Engine::apply_decision`).
        let finished = {
            let mut worker = self.decision_worker.0.borrow_mut();
            let worker = match worker.as_mut() {
                Some(worker) => worker,
                None => worker.insert(DecisionWorker::start(self.waker.clone(), self.service_clock)?),
            };
            // A scheduler turn can submit at a service timestamp newer
            // than the last committed fact. An urgent private review at
            // State::clock_ns may then precede that cut. Leave its result
            // in the single-slot channel until the writer catches up.
            // Never advance the writer or change the worker timestamp.
            if let Some(at) = worker.submitted_ns.filter(|at| *at > now_ns) {
                self.next_review_ns.set(Some(at));
                return Ok(());
            }
            // A result that finished while no review was due can wait here
            // past its cut's review (the per-source validity of the facts it
            // read); it can no longer bind, so drop it and value the current
            // cut instead.
            match worker.poll()? {
                Some(finished) if finished.evaluated.as_ref().is_ok_and(|record| now_ns >= record.value().review_ns) =>
                {
                    self.decision_notes.borrow_mut().push(DecisionNote {
                        evaluated_hawkes: finished.evaluated_hawkes,
                        sequence,
                        wal_sequence: engine.wal_sequence(),
                        now_ns,
                        trigger: None,
                        elapsed_ns: finished.elapsed_ns,
                        record: None,
                        refusal: Some("Unknown: decision cut expired before application".into()),
                        superseded: true,
                        cut_ns: finished.cut_ns,
                        cut_to_proposal_ns: finished.cut_to_proposal_ns,
                        cut_to_diff_ns: finished.cut_to_diff_ns,
                        ingress_receive_ns: finished.ingress_receive_ns,
                        applied_at_ns: None,
                        due_ns: due_ns.min(finished.cut_ns),
                        blocked: false,
                    });
                    self.submit_cut(worker, engine, now_ns, ingress_receive_ns, due_ns)?;
                    None
                }
                Some(finished) => Some(finished),
                None => {
                    if worker.submitted_ns.is_none() {
                        self.submit_cut(worker, engine, now_ns, ingress_receive_ns, due_ns)?;
                    }
                    None
                }
            }
        };
        let Some(FinishedDecision { evaluated_hawkes, sequence: evaluated_sequence, cut_ns: evaluated_ns, evaluated, elapsed_ns,
            cut_to_proposal_ns: finished_cut_to_proposal_ns,
            cut_to_diff_ns,
            ingress_receive_ns: evaluated_receive_ns }) = finished else { return Ok(()) };
        // Core also treats a new WAL sequence at an equal clock as
        // deferred. A superseded result must not fault the new model.
        let deferred = evaluated_ns < now_ns || evaluated_sequence < sequence;
        // The record's journal form was encoded by the worker: the event
        // thread applies it and links it into the chain. The record itself
        // is shared, not copied, by the event, the state and the note.
        // A worker refusal describes its input state. A binding fault
        // raised by the current writer still belongs to the current state.
        let obsolete_worker_error = evaluated_sequence < sequence && evaluated.is_err();
        // Every prepared economic cut fingerprints *all* active orders.
        // A second decision's Prepare mutates Pending before the first
        // Attempt clears WAL, invalidating both cuts. Serialize only this
        // writer mutation, never valuation, peers in one plan, independent
        // protection or the wait for a venue response after handoff.
        let handoff_conflict = !quote_read_only()
            && evaluated.as_ref().is_ok_and(|r| !r.value().plan.commands.is_empty())
            && engine.state().pending_commands().any(|(_,i)| {
                use mm_core::engine::CommandStatus;
                i.is_ordinary() && i.prepared_working_cut.is_some() && i.sent_ns.is_none()
                    && matches!(i.status, CommandStatus::Prepared | CommandStatus::Attempted)
            });
        let result = evaluated.and_then(|evaluated| {
            if handoff_conflict {
                return Err("economic preparation awaiting prior socket handoff".to_owned());
            }
            if quote_read_only() && !evaluated.value().plan.commands.is_empty() {
                engine.inspect_decision(&evaluated, now_ns)?;
            } else {
                engine.commit_decision(&evaluated, now_ns)?;
            }
            Ok(std::sync::Arc::clone(evaluated.value()))
        });
        let preview = quote_read_only() && result.as_ref().is_ok_and(|r| !r.plan.commands.is_empty());
        let applied_at_ns = if result.is_ok() && !preview {
            self.service_clock.and_then(DecisionClock::now_ns)
        } else {
            None
        };
        let mut superseded = false;
        let result = match result {
            // A deferred record that no longer binds (an order or command
            // changed, or it aged past freshness) is dropped, not a fault.
            Err(reason) if (deferred && (reason.starts_with("decision does not bind")
                || reason.starts_with("deferred decision")))
                || (obsolete_worker_error && reason.starts_with("control snapshot belongs")) => {
                superseded = true;
                Err(format!("Unknown: deferred decision superseded: {reason}"))
            }
            other => other,
        };
        let mut note = DecisionNote {
            evaluated_hawkes,
            sequence,
            wal_sequence: engine.wal_sequence(),
            now_ns,
            trigger: trigger.map(str::to_owned),
            elapsed_ns,
            record: None,
            refusal: None,
            superseded,
            cut_ns: evaluated_ns,
            cut_to_proposal_ns: finished_cut_to_proposal_ns,
            cut_to_diff_ns,
            ingress_receive_ns: evaluated_receive_ns,
            applied_at_ns,
            due_ns: due_ns.min(evaluated_ns),
            blocked: handoff_conflict,
        };
        // Only an applied record ends the wait: a superseded or refused
        // search leaves the current cut still to be valued since `due_ns`.
        self.decision_due_ns.set(result.is_err().then_some(due_ns));
        match result {
            Ok(record) if preview => {
                note.record = Some(record);
            }
            Ok(record) => {
                let mut origins = self.command_receive_ns.borrow_mut();
                origins.retain(|id, _| engine.state().commands.get(id).is_some_and(|intent| {
                    matches!(intent.status, mm_core::engine::CommandStatus::Waiting
                        | mm_core::engine::CommandStatus::Prepared)
                }));
                if let Some(receive_ns) = evaluated_receive_ns {
                    for command in &record.plan.commands {
                        origins.insert(command.id, receive_ns);
                    }
                }
                crate::stage_marks::stamp(crate::stage_marks::Mark::Decide);
                self.decisions.set(self.decisions.get() + 1);
                self.economic_candidates.set(self.economic_candidates.get().saturating_add(
                    record.decision.candidate_count().saturating_sub(1) as u64,
                ));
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
                    mm_core::control::select::Choice::Baseline | mm_core::control::select::Choice::PendingEntry => {}
                }
                note.record = Some(record);
            }
            Err(reason) => {
                if !handoff_conflict {
                    self.decision_refusals.set(self.decision_refusals.get() + 1);
                }
                // A record that cannot bind the cut is a kernel fault; every
                // other refusal (coverage, support, warm-up, account facts)
                // leaves the state as it is and is reported.
                if reason.starts_with("decision does not bind") || reason.starts_with("control snapshot belongs") {
                    engine.apply(Event::ModelFault { reason: reason.clone() })?;
                }
                if engine.state().active_orders().len() != 0
                    && let Err(risk_error) = self.resting_risk(engine.state(), now_ns)
                {
                    engine.prepare_protective_cancels(cancel_ttl_ns, now_ns, risk_error)?;
                }
                note.refusal = Some(reason);
            }
        }
        // A refusal on the unchanged cut must not wake itself forever.
        // New ingress, a superseding cut or a normal scheduler turn retries.
        let resubmit = !handoff_conflict && ((!preview && note.record.is_some())
            || superseded || engine.state().sequence != evaluated_sequence);
        self.decision_notes.borrow_mut().push(note);
        if !resubmit { return Ok(()); }
        // Refill (#407 K7): when the applied record no longer binds the
        // current cut, or a fill, terminal state or other effective change
        // arrived while it was searched, a decision is due now. Value the
        // current cut at once instead of waiting for the next event.
        if engine.state().model.is_some() && self.review_due(engine, trigger, now_ns)?
            && let Some(worker) = self.decision_worker.0.borrow_mut().as_mut()
            && worker.submitted_ns.is_none()
        {
            self.submit_cut(worker, engine, now_ns, ingress_receive_ns, self.decision_due_ns.get().unwrap_or(now_ns))?;
            if self.decision_due_ns.get().is_none() {
                self.decision_due_ns.set(Some(now_ns));
            }
        }
        Ok(())
    }
    /// Submit the current state with its Core cut (`Engine::shared_cut`) to
    /// the search. A state the writer cannot name a WAL record for is not
    /// decided this turn: an Unknown note, never a session error.
    fn submit_cut(
        &self, worker: &mut DecisionWorker, engine: &Engine, now_ns: u64, ingress_receive_ns: Option<u64>, due_ns: u64,
    ) -> Result<()> {
        match engine.shared_cut() {
            Ok(cut) => worker.submit(cut, now_ns, ingress_receive_ns, self.service_clock),
            Err(reason) => {
                self.decision_notes.borrow_mut().push(DecisionNote {
                    evaluated_hawkes: None,
                    sequence: engine.state().sequence,
                    wal_sequence: engine.wal_sequence(),
                    now_ns,
                    trigger: None,
                    elapsed_ns: 0,
                    record: None,
                    refusal: Some(format!("Unknown: no Core cut for the decision: {reason}")),
                    superseded: false,
                    cut_ns: now_ns,
                    cut_to_proposal_ns: None,
                    cut_to_diff_ns: None,
                    ingress_receive_ns,
                    applied_at_ns: None,
                    due_ns,
                    blocked: false,
                });
                Ok(())
            }
        }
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
        frame: Frame,
        apply_ns: u64,
        public_transport: bool,
        live_ingress: bool,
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
            frame: std::sync::Arc::new(frame),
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
                self.observe_model(engine, None, apply_ns, false)?;
            }
            return Ok(sequence);
        }
        if self.defer_economic_review {
            self.pending_review_source = Some(source);
            self.observe_model(engine, None, apply_ns, false)?;
        } else {
            self.observe_model(engine, Some(&source), apply_ns, true)?;
        }
        self.refresh_health(engine, apply_ns)?;
        Ok(sequence)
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
    pub(crate) fn public_decoded_at(
        &mut self,
        engine: &mut Engine,
        frame: PublicFrame,
        receive_ns: u64,
        apply_ns: u64,
        connection: Option<u32>,
        wall_time_ns: Option<u64>,
        sampled_receive_ns: Option<u64>,
    ) -> Result<Option<u64>> {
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
        let event = event.map(|event| {
            let observation = self.market.observation(
                &event,
                &evidence_sha256,
                connection,
                sampled_receive_ns,
                connection.map(|_| self.binding.environment.as_str().into()),
            );
            (event, observation)
        });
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
                    return Ok(None);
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
            // Late missing public evidence is not replayed into today's BBO,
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
                evidence_hash: evidence_sha256,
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
            return result.map(Some);
        }
        // Any frame on the public connection proves it alive at `receive_ns`;
        // health derived while committing this frame must already see that.
        let previous = std::mem::replace(&mut self.last_public_transport_ns, receive_ns);
        let previous_depth = self.last_depth_transport_ns;
        if event.as_ref().is_ok_and(|(_, observation)| matches!(
            observation.stream,
            mm_core::input::PublicStream::DepthDelta | mm_core::input::PublicStream::DepthSnapshot
        )) {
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
                evidence_sha256,
                receive_ns,
            )?;
            awaiting_bridge = Some(awaiting);
            let Some(mut frame) = frame else {
                self.refresh_health(engine, apply_ns)?;
                return Ok(None);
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
            result.map(Some)
        })();
        if let Some(awaiting) = awaiting_bridge
            && (committed.is_ok() || facts_committed)
        {
            self.market.set_awaiting_bridge(awaiting);
        }
        match committed {
            Ok(sequence) => Ok(sequence),
            Err(reason) => {
                if !facts_committed {
                    self.last_public_transport_ns = previous;
                    self.last_depth_transport_ns = previous_depth;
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
    fn private_facts(
        &self,
        state: &mm_core::engine::State,
        evidence: &private::PrivateEvidence,
        receive_ns: u64,
    ) -> Result<private::FillBatch> {
        let update = &evidence.update;
        let mut batch = private::stage_fills(&self.binding, state, &evidence.fills)?;
        if let Some(account) = evidence.account.as_ref().filter(|a| a.reason.as_deref() == Some("FUNDING_FEE"))
            && let Some(transaction_ms) = evidence.transaction_ms
            && let Some(positions) = &account.positions
        {
            let mut own = positions.iter().filter(|p| p.symbol.as_deref() == Some(&self.binding.contract.identity.instrument)
                && p.position_side.as_deref() == Some("BOTH"));
            if let Some(position) = own.next() && own.next().is_none() && let Some(amount) = &position.amount {
                batch.facts.push(mm_core::input::Fact::FundingPosition {
                    transaction_ms, quantity_atoms: mm_core::atoms(amount, self.binding.contract.units().quantity_decimals)?,
                });
            }
        }
        // Keep the terminal in the very same canonical/WAL transaction as
        // its last TRADE. The joint law consumes one notification, not two
        // independent hazards; the ledger still books only the actual fill.
        // Another contract's order update carries no order state of ours:
        // it is account evidence only (`evidence.foreign` latches the
        // account refresh).
        if evidence.event == "ORDER_TRADE_UPDATE" && !evidence.foreign {
            // Keep independently identified fills, but never release a resting
            // order or acknowledge a command from an incoherent event pair.
            if !matches!(
                (update.execution.as_deref(), update.status.as_deref()),
                (Some("NEW"), Some("NEW"))
                    | (Some("TRADE"), Some("PARTIALLY_FILLED" | "FILLED"))
                    | (Some("AMENDMENT"), Some("NEW" | "PARTIALLY_FILLED"))
                    | (Some("CANCELED"), Some("CANCELED"))
                    | (Some("EXPIRED"), Some("EXPIRED" | "EXPIRED_IN_MATCH"))
                    | (Some("REJECTED"), Some("REJECTED"))
            ) || update.transaction_ms.is_none_or(|ms| ms == 0)
            {
                batch.requires_account_refresh = true;
                return Ok(batch);
            }
            if update.execution.as_deref() == Some("AMENDMENT") {
                let raw_id = update.modify_id.ok_or("amendment lacks modifyId")?;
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
                let effective_ms = update.transaction_ms.ok_or("amendment lacks transaction time")?;
                let managed = state.orders.get(&order_id).ok_or("unknown amended order")?;
                let current_generation = managed.generation;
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
                    && current_generation >= new_generation;
                if key.id != order_id
                    || unresolved && key.generation != current_generation
                    || new_generation <= key.generation
                    || !unresolved && !confirmed_replay
                    || observed.side != managed.order.side
                    || observed.total != expected_total
                    || observed.price != Some(expected_price)
                {
                    return Err("amendment event conflicts with durable command".into());
                }
                stage_private_entry(
                    &mut batch, intent, observed, effective_ms, receive_ns, &evidence.evidence_hash,
                )?;
            } else if update.execution.as_deref() == Some("NEW")
                && update.status.as_deref() == Some("NEW")
            {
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
                        let (side, price, lots) = match &intent.command.action {
                            Action::Post { side, price, lots, .. } => (*side,
                                price.checked_mul(self.binding.contract.units().tick).ok_or("new order price overflow")?,
                                lots.checked_mul(self.binding.contract.units().lot).ok_or("new order quantity overflow")?),
                            _ => return Err("new order event matched a non-post command".into()),
                        };
                        if observed.side != i64::from(side) || observed.price != Some(price) || observed.total != lots {
                            return Err("new order event conflicts with attempted post".into());
                        }
                        let effective_ms = update.transaction_ms.ok_or("new order event lacks transaction time")?;
                        stage_private_entry(
                            &mut batch, intent, observed, effective_ms, receive_ns, &evidence.evidence_hash,
                        )?;
                    }
                }
            }
            let status = update.status.as_deref().ok_or("private order status absent")?;
            if matches!(
                status,
                "FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" | "REJECTED"
            ) {
                let event_ms = update.transaction_ms.ok_or("terminal lacks transaction time")?;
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
                    // An amend in flight reserves the more expensive price.
                    // Its cancellation was checked against the previous limit.
                    if generation != managed.generation
                        || (cancelled_amendment.is_none()
                            && !matches!(managed.order.pending, Pending::Amend { .. } | Pending::UnknownAmend { .. })
                            && observed.price != Some(state.venue_order_price(id)?))
                    {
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
                                rejection_rule: None,
                                total,
                                filled,
                                terminal: true,
                                effective_ms: None,
                                placed_ms: None,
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
                        transaction_ms: Some(event_ms),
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
        evidence: Result<private::PrivateEvidence>,
        receive_ns: u64,
        apply_ns: u64,
        wall_time_ns: Option<u64>,
    ) -> Result<u64> {
        let evidence = evidence?;
        // The name of an unknown event is the venue's own text: it is
        // logged, never a key of the journal's source table.
        let source = if evidence.unknown {
            "private/unknown".to_owned()
        } else {
            format!("private/{}", evidence.event.trim_end_matches("_snapshot"))
        };
        let private::FillBatch {
            facts,
            external,
            requires_account_refresh: private_refresh,
        } = self.private_facts(engine.state(), &evidence, receive_ns)?;
        let event = Some(evidence.event.as_str());
        let foreign_contract_event = evidence.foreign;
        // An ORDER delta carries no ledger fact. Check the booked position,
        // fee and equivalent cash before publishing this frame's health.
        let paired_account = event == Some("ACCOUNT_UPDATE")
            && evidence.account.as_ref().is_some_and(|account| {
                crate::binance_account::corroborates_fill(&self.binding, engine.state(), account)
                    .unwrap_or(false)
            });
        // A fill reaches us as TRADE_LITE (no fee), ORDER_TRADE_UPDATE (fee)
        // and an order-caused ACCOUNT_UPDATE, in any order and with venue
        // times up to a millisecond apart (Tokyo WAL). An ACCOUNT_UPDATE that
        // cannot pair yet is held and corroborated against the ledger once
        // the own fill frames have booked it; any other private event first,
        // or a mismatch once the fee is booked, latches the refresh. The fill
        // voids the account health, so no risk is admitted meanwhile. Every
        // own fill used to force a minute-spaced full reconciliation.
        let deferred = self.account_update_pending();
        let own_fill_frame = !evidence.fills.is_empty() && external == 0;
        let fee_booked = evidence.fills.iter().any(|f| f.fee.is_some());
        if deferred && !own_fill_frame {
            eprintln!("account refresh required: held ACCOUNT_UPDATE not followed by its fill");
            engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
            })?;
            self.deferred_account = None;
        }
        let defer_account = event == Some("ACCOUNT_UPDATE")
            && !paired_account
            && evidence
                .account
                .as_ref()
                .is_some_and(|account| account.reason.as_deref() == Some("ORDER"));
        if defer_account {
            // Before the first fill the previous health grant can still be
            // live. Block its use through this frame and any later recheck.
            let cursor = engine.state().source_sequences.get("private/ACCOUNT_UPDATE")
                .map_or(Some(1),|(n,_)| n.checked_add(1)).ok_or("private account sequence overflow")?;
            self.deferred_account = evidence.account.clone().map(|a| (cursor,evidence.transaction_ms,a));
        }
        // The fill classifier cannot see an external resting order before its
        // first execution. A namespace match alone is not proof of ownership.
        let unknown_order = evidence.orders.iter().any(|order| {
            order
                .client_id
                .as_deref()
                .and_then(|client| self.binding.order_id(client).ok())
                .is_none_or(|id| !engine.state().orders.contains_key(&id))
        });
        let requires_account_refresh = private_refresh
            || foreign_contract_event || evidence.unknown || external > 0 || unknown_order
            || evidence.update.execution.as_deref() == Some("CALCULATED")
            || matches!(
                event,
                Some("MARGIN_CALL" | "ACCOUNT_CONFIG_UPDATE")
            ) || (event == Some("ACCOUNT_UPDATE") && !paired_account && !defer_account);
        // Commit the risk lock before this private frame can advance the
        // model. Otherwise a stale account health snapshot could authorize a
        // decision in between observing the event and applying its halt.
        if requires_account_refresh {
            eprintln!(
                "account refresh required: private event {event:?}, external {external}, unknown order \
                 {unknown_order}, foreign contract {foreign_contract_event}, private evidence refresh \
                 {private_refresh}"
            );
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
        // CALCULATED can identify a liquidation execution independently
        // of the shape of its client order ID. It proves a venue event,
        // not its cash settlement or the account's terminal wealth.
        if forced.is_empty() && !foreign_contract_event
            && evidence.update.execution.as_deref() == Some("CALCULATED")
        {
            forced.push(LIQUIDATION_EXECUTION_HALT);
        }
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
            exchange_time_ns: evidence
                .transaction_ms
                .or(evidence.event_ms)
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
        let prior_booking = engine.state().operating_ledger.last_booking_sequence();
        let execution = if own_fill_frame && fee_booked && !requires_account_refresh {
            match frame.facts.as_slice() {
                [mm_core::input::Fact::Fill { generation: Some(_), trade, .. }, ..]
                    if trade.maker == Some(true) && trade.fee.is_some()
                        && trade.managed_order_id.is_some() && trade.native_trade_id.is_some()
                        && trade.forced_close_reason.is_none() => trade.execution_ms.map(|ms| (trade.id,ms)),
                _ => None,
            }
        } else { None };
        let delta = self.own_execution.filter(|cut| paired_account && !requires_account_refresh
            && frame.facts.is_empty() && Some(cut.transaction_ms) == evidence.transaction_ms);
        let result = self.apply_frame(engine, frame, apply_ns, false, true);
        let committed = engine
            .state()
            .source_sequences
            .get(&source)
            .is_some_and(|(s, h)| *s == sequence && *h == evidence_hash);
        if committed {
            // A post-commit model or health error cannot roll back the facts.
            self.last_private_transport_ns = receive_ns;
            let state = engine.state();
            self.own_execution = execution.and_then(|(trade,transaction_ms)| {
                let booking = state.operating_ledger.last_booking_sequence()?;
                if Some(booking) == prior_booking || result.is_err() { return None; }
                let cut = BookingCut { transaction_ms, trade, booking,
                    position:state.ledger.position, cash_events:state.ledger.cash_event_count() };
                cut.current(state).then_some(cut)
            });
            self.paired_delta = delta.filter(|cut| result.is_ok() && cut.current(state))
                .and_then(|cut| evidence.account.clone().map(|a| (sequence,cut,a)));
            if own_fill_frame && let Some((cursor,ms,packet)) = self.deferred_account.take() {
                let corroborated = crate::binance_account::corroborates_fill(&self.binding, engine.state(), &packet)
                    .unwrap_or(false);
                if corroborated && let Some(cut) = self.own_execution.filter(|cut| Some(cut.transaction_ms) == ms) {
                    self.paired_delta = Some((cursor,cut,packet));
                    self.own_execution = None;
                } else if !corroborated && !fee_booked {
                    self.deferred_account = Some((cursor,ms,packet));
                } else if !corroborated {
                    eprintln!("account refresh required: held ACCOUNT_UPDATE does not match the booked fill");
                    engine.apply(Event::Trip {
                        reason: "account_refresh_required".into(),
                    })?;
                }
            }
        } else if defer_account || deferred {
            engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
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
        self.check_engine(engine)?;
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
}

impl DecisionWorker {
    /// `waker`: called when a result is ready, so the event thread applies
    /// it at once instead of at its next turn for another reason.
    fn start(waker: Option<crate::wake::Waker>, clock: Option<DecisionClock>) -> Result<Self> {
        // Driver sets a thread-local ceiling on the writer. A newly
        // spawned thread otherwise gets u64::MAX and can spend half the
        // entire market freshness window on an already superseded cut.
        let ceiling = mm_core::control::select::EVENT_THREAD_COMPUTE_BUDGET_NS.with(std::cell::Cell::get);
        let (jobs, inbox) = std::sync::mpsc::channel::<DecisionJob>();
        let (outbox, results) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("decision".into())
            .spawn(move || {
                // Linux nice is per thread: the event thread goes first.
                crate::model_lifecycle::lower_priority();
                use crate::model_lifecycle::resource_pressure::{check_solver_memory, with_solver_memory};
                mm_core::control::select::DECISION_HEADROOM.set(Some(
                    crate::model_lifecycle::resource_pressure::unreserved_memory_headroom,
                ));
                mm_core::control::select::DECISION_SCRATCH_RELEASE.set(Some(
                    crate::model_lifecycle::resource_pressure::release_solver_scratch,
                ));
                while let Ok(DecisionJob { state, core_cut, cut_ns, ingress_receive_ns, cut_available_at }) = inbox.recv() {
                    // Yield time for durable application before the cut
                    // expires. Queueing already spent counts against it.
                    let started = std::time::Instant::now();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let now_ns = match clock {
                            Some(clock) => clock.now_ns().ok_or("Unknown: decision clock overflow")?,
                            None => cut_ns,
                        };
                        let wait = now_ns.checked_sub(cut_ns).ok_or("Unknown: decision clock regressed")?;
                        let remaining = ceiling.checked_sub(wait).filter(|ns| *ns > 0)
                            .ok_or("Unknown: decision queue consumed the compute budget")?;
                        let freshness = state.market_applicable_until_ns(cut_ns).saturating_sub(now_ns);
                        let budget = remaining.min(freshness / 2);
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
        Ok(Self { jobs, results, submitted_ns: None })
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
