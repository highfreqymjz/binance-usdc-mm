//! Learning consumes immutable live commits in sequence. A discontinuity
//! retires the affected generation, including outstanding solve results.
//! The observer never opens the journal or replays market samples. Private measurements are scoped to this process.
use super::{
    background::{self, BackgroundStatus, Kind, Shortage},
    learner::{Awaits, CommandReconciliation, QuotePublisher, ExecutionInputs, LearnerState, Publication},
    public_learner::{self, FitJob, MarketCandidate, PublicState, Scored},
    *,
};
use crate::daemon::ConfigFile;
use mm_core::{control::snapshot::ControlSnapshot, engine::Follower};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Mutex, OnceLock, mpsc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};


/// What learning costs: the observation thread's work on the records, and
/// how far it is behind the commit path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct LearningCost {
    /// Committed records not yet observed, and the Core clock at the head
    /// minus the Core clock at the observed cut: no unobserved record is
    /// older than that. The largest of each in this run.
    pub backlog_records: u64,
    pub backlog_lag_ns: u64,
    pub backlog_maximum_records: u64,
    pub backlog_maximum_lag_ns: u64,
    /// Lost live observations and the upper bound in empty records.
    pub queue_overflows: u64,
    pub queue_capacity: u64,
    /// Events observed: each quote of a run is one.
    pub observed_records: u64,
    /// Forming again the states between the quotes of a run.
    pub run_states_ns: u64,
    pub observe_total_ns: u64,
    pub fit_prepare_ns: u64,
    pub candidate_track_ns: u64,
    pub control_observe_ns: u64,
    pub public_observe_ns: u64,
    pub discarded_gap_prefix: u64,
    pub observe_maximum_ns: u64,
    /// Copying the statistics for the last solve only.
    pub last_snapshot_ns: Option<u64>,
    pub maximum_snapshot_ns: u64,
    pub snapshots: u64,
    pub snapshot_total_ns: u64,
    /// Encoding the public learner's operator status.
    pub status_encodings: u64,
    pub status_encode_total_ns: u64,
    pub status_encode_maximum_ns: u64,
}

/// The statistics the Trader learns, owned by the observation thread.
pub(crate) struct Learning {
    config: Arc<ConfigFile>,
    spec: crate::learning_window::Spec,
    control: LearnerState,
    public: PublicState,
    ready_fit: Option<Box<FitJob>>,
    started_at: u64,
    /// An observation failed: nothing more is observed, snapshotted or
    /// published until the host restarts the statistics at the Core head.
    /// The installed model and control stay until their own validity ends.
    failure: Option<String>,
    cost: LearningCost,
}

impl Learning {
    fn new(config: Arc<ConfigFile>) -> Result<Self> {
        let spec = config.public_learning.as_ref().ok_or("learning requires the public policy")?
            .spec(&config.core.contract.limits)?;
        Ok(Self {
            config,
            spec,
            control: LearnerState::default(),
            public: PublicState::default(),
            ready_fit: None,
            started_at: 0,
            failure: None,
            cost: LearningCost::default(),
        })
    }

    /// Whether the record is new here. It must then follow the last one.
    fn follows(&self, sequence: u64, hash: [u8; 32]) -> Result<bool> {
        if self.control.observed().as_ref() != self.public.position() {
            return Err("private and public learning WAL cuts differ".into());
        }
        let Some((observed, observed_hash)) = self.control.observed() else { return Ok(true) };
        if sequence == observed && hash == observed_hash {
            return Ok(false);
        }
        if observed.checked_add(1) != Some(sequence) {
            return Err("learning record does not follow its observed WAL cut".into());
        }
        Ok(true)
    }

    fn observe_step(
        &mut self, sequence: u64, hash: [u8; 32], before: &Arc<State>, event: &Event, after: &Arc<State>,
    ) -> Result<()> {
        if matches!(event, Event::BeginWarmup | Event::BeginPublicStudy) {
            if self.control.observed().is_some() {
                let mut next=Self::new(Arc::clone(&self.config))?;
                next.control.carry_measurements(&self.control);
                *self=next;
            }
        } else {
            let started = Instant::now();
            self.control.track_candidate(self.public.incumbent(), before);
            self.cost.candidate_track_ns = self.cost.candidate_track_ns.saturating_add(started.elapsed().as_nanos() as u64);
        }
        let started = Instant::now();
        self.control.observe(&self.config, sequence, hash, before, event, after)?;
        self.cost.control_observe_ns = self.cost.control_observe_ns.saturating_add(started.elapsed().as_nanos() as u64);
        let started = Instant::now();
        self.public.observe(&self.spec, sequence, before, event, after)?;
        self.cost.public_observe_ns = self.cost.public_observe_ns.saturating_add(started.elapsed().as_nanos() as u64);
        Ok(())
    }

    /// One committed record. The quotes of a run are observed one by one,
    /// each between the states it was applied to and left. What is formed at
    /// any of them names the record before: only that is wholly observed.
    fn observe(&mut self, sequence: u64, hash: [u8; 32], before: &Arc<State>, event: &Event, after: &Arc<State>, contract: &str) {
        if self.failure.is_some() {
            return;
        }
        let observed = self.follows(sequence, hash).and_then(|new| {
            if !new { return Ok(()); }
            let Event::EvidenceRun { frames, applied_ns } = event else {
                self.observe_event(sequence, hash, before, event, after, contract)?;
                self.public.reached((sequence, hash));
                return Ok(());
            };
            let mut from = Arc::clone(before);
            for (i, (frame, &applied_ns)) in frames.iter().zip(applied_ns).enumerate() {
                let forming = Instant::now();
                let to = if i + 1 == frames.len() { Arc::clone(after) }
                    else { Arc::new(from.after_run_quote(frame, applied_ns)?) };
                self.cost.run_states_ns = self.cost.run_states_ns.saturating_add(forming.elapsed().as_nanos() as u64);
                self.observe_event(sequence, hash, &from, &Event::EvidenceApplied {
                    frame: Arc::clone(frame), applied_ns, public_transport: true,
                }, &to, contract)?;
                from = to;
            }
            self.public.reached((sequence, hash));
            Ok(())
        });
        if let Err(reason) = observed {
            self.failure = Some(format!("learning stopped at WAL record {sequence}: {reason}"));
        }
    }

    fn observe_event(
        &mut self, sequence: u64, hash: [u8; 32], before: &Arc<State>, event: &Event, after: &Arc<State>, contract: &str,
    ) -> Result<()> {
        let started = Instant::now();
        // Freeze only a closed training packet. The first strictly later
        // receipt never enters its own fit.
        if self.ready_fit.is_none()
            && let Event::EvidenceApplied { frame, .. } = event
            && crate::session::LearningReceipt::observes_history_frame(frame)
            && frame.facts.iter().any(|fact| matches!(fact,
                mm_core::input::Fact::PublicObservation(observation) if !observation.historical))
            && before.source_sequences.get(&frame.source) != after.source_sequences.get(&frame.source)
            && let Some(policy) = self.config.public_learning.as_ref()
        {
            self.ready_fit = self.public.start_fit(
                policy, contract, &self.config.binding.contract.identity.instrument, frame.receive_ns,
            ).map(Box::new);
        }
        self.cost.fit_prepare_ns = self.cost.fit_prepare_ns.saturating_add(started.elapsed().as_nanos() as u64);
        let observed = self.observe_step(sequence, hash, before, event, after);
        let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let cost = &mut self.cost;
        cost.observed_records = cost.observed_records.saturating_add(1);
        cost.observe_total_ns = cost.observe_total_ns.saturating_add(elapsed);
        cost.observe_maximum_ns = cost.observe_maximum_ns.max(elapsed);
        observed
    }

    fn note_snapshot(&mut self, started: Instant) {
        let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.cost.last_snapshot_ns = Some(elapsed);
        self.cost.maximum_snapshot_ns = self.cost.maximum_snapshot_ns.max(elapsed);
        self.cost.snapshots = self.cost.snapshots.saturating_add(1);
        self.cost.snapshot_total_ns = self.cost.snapshot_total_ns.saturating_add(elapsed);
    }

    fn note_status_encoding(&mut self, started: Instant) {
        let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.cost.status_encodings = self.cost.status_encodings.saturating_add(1);
        self.cost.status_encode_total_ns = self.cost.status_encode_total_ns.saturating_add(elapsed);
        self.cost.status_encode_maximum_ns = self.cost.status_encode_maximum_ns.max(elapsed);
    }

}

/// A committed record as the commit path hands it over: the event and the
/// writer's state after it.
struct Record {
    charge_bytes: u64,
    sequence: u64,
    hash: [u8; 32],
    event: Event,
    after: Arc<State>,
}

/// What reaches the observation thread besides records.
enum Control {
    /// Finished work of the learning thread.
    Outcome(Outcome),
    /// The host is gone: nothing more is observed.
    Stop,
}

/// What the event thread and the observation thread share besides the
/// record queue. The event thread only stores and loads here; the locks
/// guard single slots that either side holds for a move.
#[derive(Default)]
struct Flow {
    status_errors: AtomicU64,
    publication_reserve_ns: AtomicU64,
    /// A single paired observation from an installed nonflat release.
    renewal_lead_ns: AtomicU64,
    /// The observation thread, to wake it.
    observer: OnceLock<std::thread::Thread>,
    notified: AtomicBool,
    /// The last committed record and the Core clock there.
    head: AtomicU64,
    head_clock_ns: AtomicU64,
    /// The last record observed and the Core clock there.
    cut: AtomicU64,
    cut_clock_ns: AtomicU64,
    /// Charged bytes released by the observation thread.
    dequeued: AtomicU64,
    capacity: AtomicU64,
    overflows: AtomicU64,
    last_gap: AtomicU64,
    stopped: AtomicBool,
    /// Statistics stopped, were formed again or could not be: for the run
    /// log, until the lifecycle takes it.
    alarm: Mutex<Option<String>>,
    /// Latest report from the live observation thread.
    report: Mutex<Arc<Report>>,
    /// Changes in what background work waits for and in what the fast
    /// path is served by, oldest first, for the run log, until the
    /// lifecycle takes them.
    notes: Mutex<VecDeque<String>>,
    /// When the oldest control solve request not yet started became due
    /// (`background::elapsed_ns` plus one; 0: none waits).
    solve_pending_since_ns: AtomicU64,
}

// Either thread exiting, including an unwind, invalidates the pair.
struct ThreadExit(Arc<Flow>);
impl Drop for ThreadExit {
    fn drop(&mut self) {
        self.0.stopped.store(true, Ordering::Release);
        self.0.wake();
    }
}

impl Flow {
    fn wake(&self) {
        self.notified.store(true, Ordering::Release);
        if let Some(observer) = self.observer.get() {
            observer.unpark();
        }
    }

    fn slot<T>(slot: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn alarm(&self, detail: String) {
        *Self::slot(&self.alarm) = Some(detail);
    }
}

// Charge the record and its retained allocations in the same units.
// One indivisible record may enter an empty queue to ensure progress.
fn admits_record(occupied:u64, charge:u64, budget:u64)->bool {
    occupied==0 || charge<=budget.saturating_sub(occupied)
}

#[test]
fn partial_record_allocations_share_unused_budget() {
    let record=size_of::<Record>() as u64;
    let charge=record+1;
    let budget=2*charge;
    assert!(admits_record(charge,charge,budget));
    assert!(!admits_record(charge,charge,budget-1));
    assert!(admits_record(0,charge,record));
    assert!(!admits_record(charge,charge,record));
}

/// The commit path's whole part in learning: hand the committed event and
/// the state after it to the observation thread if its queue has room.
fn commit_observer(records: mpsc::Sender<Record>, flow: Arc<Flow>)
    -> impl FnMut(u64, [u8; 32], Event, &Arc<State>) + Send
{
    let mut queued = 0u64;
    move |sequence, chain_hash, event, after| {
        let budget = u64::from(after.calibration_index_budget_bytes());
        let capacity = (budget / size_of::<Record>() as u64).max(1);
        flow.capacity.store(capacity, Ordering::Relaxed);
        // Charge the retained facts without serializing the event on the writer.
        let facts = match &event {
            Event::EvidenceFrame(frame) | Event::EvidenceApplied { frame, .. } =>
                frame.facts.capacity() * size_of::<mm_core::input::Fact>()
                + frame.facts.iter().map(|fact| {
                    let levels = match fact {
                        mm_core::input::Fact::BookDelta(d) => d.bids.capacity() + d.asks.capacity(),
                        mm_core::input::Fact::BookSnapshot(b) => b.bids.capacity() + b.asks.capacity(),
                        _ => 0,
                    };
                    levels * size_of::<mm_core::facts::Level>()
                }).sum::<usize>(),
            // The run owns its frames, their apply times and an array of handles.
            Event::EvidenceRun { frames, .. } => frames.iter().map(|frame| size_of_val(frame)
                + size_of::<mm_core::input::Frame>()
                + size_of::<u64>()
                + frame.facts.capacity() * size_of::<mm_core::input::Fact>()).sum(),
            _ => 0,
        };
        let charge_bytes = size_of::<Record>() as u64 + facts as u64;
        let occupied = queued.wrapping_sub(flow.dequeued.load(Ordering::Acquire));
        if admits_record(occupied,charge_bytes,budget) {
            let record = Record { charge_bytes, sequence, hash: chain_hash, event, after: Arc::clone(after) };
            if records.send(record).is_err() {
                flow.stopped.store(true, Ordering::Release);
            }
            queued = queued.wrapping_add(charge_bytes);
        } else {
            flow.last_gap.store(sequence, Ordering::Release);
            flow.overflows.fetch_add(1, Ordering::Relaxed);
        }
        flow.head_clock_ns.store(after.clock_ns, Ordering::Relaxed);
        flow.head.store(sequence, Ordering::Release);
        flow.wake();
    }
}

enum Job {
    /// A warmup fit of learning generation `.0`.
    Fit(u64, FitJob),
    /// A solve of statistics of learning generation `.0`.
    Solve(u64, Box<SolveJob>),
    /// The status slot holds a newer operator status to write.
    Status,
}

/// What a control pass reads besides the cut it stands at: every input of
/// the model and of the reference that does not move with the cut alone.
/// While these are unchanged and the reference in force serves, another pass
/// would rebuild what is already published; the Core cut advancing is not by
/// itself a reason to solve (final design §6.2: publication driven by evidence).
#[derive(Default, PartialEq)]
struct Dependencies {
    incumbent: Option<(String, u64, bool)>,
    installed_parameters: Option<String>,
    mark_receipt: Option<u64>,
    covered_mark_start: Option<u64>,
    /// The held review time, once new scored evidence can advance it.
    due_review: Option<u64>,
    /// A fit on another feature or decay basis can become eligible
    /// without a parameter change, trade, or change in the touch.
    candidate_stays: bool,
    /// Physical prices and quantities, independent of receipt time.
    touch: Option<[i64; 4]>,
    external_touch: Option<mm_core::control::market::Touch>,
    order_root: Option<String>,
    /// A round trip can leave both the touch and the net position unchanged.
    booked_trades: usize,
    last_print_id: Option<u64>,
    /// The price response's attributed trade evidence.
    impact_evidence: ([u64; 2], u64),
    model_available: bool,
    memory_formation: Option<u64>,
    /// The own-order statistics behind the command and queue laws.
    execution: Option<ExecutionInputs>,
    /// The evidence at this cut refutes a law of the solver's model: which
    /// one, and the laws it was tested against.
    laws_refuted: Option<(&'static str, super::learner::EvaluatedLaws)>,
    /// The installed model has no queue filter budget (#819: every queue
    /// law Unknown, no quote), no publication waiting to install carries
    /// one, and this host can measure one now (memory headroom observed, a
    /// time share left): a pass forms it. While no probe has formed an entry
    /// yet, this holds the ID of the Core's last public trade (the cold
    /// probe's input), so a pass that formed none is retried once a new
    /// trade arrives; once a probe has, it holds None.
    queue_filter_budget_due: Option<Option<u64>>,
    /// Reconciled equity is known and positive: all a release needs of it
    /// (`bind_market`). Its amount moves with every midpoint while inventory
    /// is held, and each decision reads it at its own cut.
    wealth_positive: bool,
}

impl Dependencies {
    fn at(
        state: &State, learning: &Learning, laws_evaluated: Option<&super::learner::EvaluatedLaws>,
        pending: Option<&Publication>, public_only: bool,
    ) -> Result<Self> {
        let laws_refuted = match laws_evaluated {
            Some(laws) => learning.control.refuted(laws, state)?.map(|name| (name, laws.clone())),
            None => None,
        };
        Ok(Self {
            installed_parameters: state.model.as_ref().map(|model| model.market.parameters_sha256.clone()),
            incumbent: learning.public.incumbent().map(|candidate| {
                (candidate.parameters_sha256.clone(), candidate.time_origin_ns,
                    candidate.prospective.is_some())
            }),
            candidate_stays: learning.public.incumbent().is_some_and(|candidate|
                learning.control.has_candidate_stays(candidate, state)),
            mark_receipt: learning.public.official_mark().receipt_sequence(),
            covered_mark_start: learning.public.official_mark().covered_mark_start(state),
            due_review: pending.map(|p| p.model.review_at_ns)
                .or_else(|| state.model.as_ref().map(|m| m.review_at_ns))
                .filter(|&held| state.clock_ns >= held
                    && super::review_enabled(public_only, state.control.is_some(), pending.is_some_and(|p| p.snapshot.is_some()))
                    && learning.public.review_at_ns(state.clock_ns).is_some_and(|next| next > held)),
            touch: state.last_ticker.as_ref().map(|b| [b.bid, b.bid_quantity, b.ask, b.ask_quantity]),
            external_touch: state.external_touch().ok(),
            order_root: if public_only { None } else { state.release_order_root()? },
            booked_trades: state.ledger.trade_count(),
            last_print_id: state.last_public_trade.as_ref().map(|t| t.trade_id),
            impact_evidence: learning.public.official_mark().impact_evidence(),
            memory_formation: state.model_since_ns,
            model_available: state.model_fault.is_none() && state.model_unavailable.is_none()
                && state.model.is_some(),
            execution: (!public_only).then(|| learning.control.execution_inputs()),
            laws_refuted,
            queue_filter_budget_due: (!public_only && state.model.as_ref().is_some_and(|model| model.queue_filter_budget.is_none())
                && pending.is_none_or(|publication| publication.model.queue_filter_budget.is_none())
                && super::resource_pressure::unreserved_memory_headroom().is_some()
                && super::resource_pressure::queue_filter_share_ns(crate::runlog::application_window()).is_some())
                .then(|| (super::resource_pressure::queue_filter_probes() == 0)
                    .then(|| state.last_public_trade.as_ref().map(|trade| trade.trade_id)).flatten()),
            wealth_positive: !public_only && state.reconciled_economic_wealth().is_ok_and(|wealth| wealth.lower > 0.),
        })
    }

    fn spread(&self) -> Option<i64> {
        self.external_touch.as_ref().and_then(|t| t.ask_ticks.checked_sub(t.bid_ticks))
    }

    /// The law refuted at `later`, unless a pass already answered the
    /// refutation of these same laws.
    fn newly_refuted(&self, later: &Self) -> Option<&'static str> {
        later.laws_refuted.as_ref()
            .filter(|(_, laws)| self.laws_refuted.as_ref().is_none_or(|(_, judged)| judged != laws))
            .map(|&(name, _)| name)
    }

    /// The first input that differs from `later`, by name.
    fn changed(&self, later: &Self) -> Option<&'static str> {
        let refuted = self.newly_refuted(later);
        [
            (self.memory_formation != later.memory_formation, "memory_formation"),
            (self.incumbent != later.incumbent, "market_law"),
            (self.installed_parameters != later.installed_parameters, "applied_parameters"),
            (self.model_available != later.model_available, "model_availability"),
            (!self.candidate_stays && later.candidate_stays, "candidate_stays"),
            (later.due_review.is_some() && self.due_review != later.due_review, "market_review"),
            (self.booked_trades != later.booked_trades, "booked_trades"),
            // The pass reads the external spread and nothing else of the
            // touch (`SolveJob::spread`). Every ticker update changes a
            // touch size: 4542 of 5843 passes in five minutes on Tokyo
            // started for that alone. A reference which the new prices
            // leave unserved asks for its pass by the cut below.
            (self.spread() != later.spread() || self.touch.is_some() != later.touch.is_some(), "touch"),
            (self.impact_evidence != later.impact_evidence, "trade_attribution"),
            (self.order_root != later.order_root, "order_obligations"),
            (self.covered_mark_start != later.covered_mark_start, "mark_coverage"),
            (self.execution != later.execution, "execution_statistics"),
            (refuted.is_some(), refuted.unwrap_or_default()),
            // Becoming due, or a new trade for a cold probe that formed no
            // entry, asks for a pass; no longer due (the budget published
            // or installed) changes nothing the pass would rebuild.
            (later.queue_filter_budget_due.is_some() && self.queue_filter_budget_due != later.queue_filter_budget_due,
             "queue_filter_budget"),
            (self.wealth_positive != later.wealth_positive, "operating_wealth"),
        ].into_iter().find_map(|(differs, name)| differs.then_some(name))
    }
}

#[test]
fn a_refutation_asks_for_one_pass_and_growing_evidence_for_none() {
    let refuted = |laws: &super::learner::EvaluatedLaws| Dependencies {
        laws_refuted: Some(("removal_odds_changed", laws.clone())), ..Dependencies::default()
    };
    let first = super::learner::EvaluatedLaws::default();
    let mut second = first.clone();
    second.touch = super::learner::TouchEvidence::covering(1.);
    let quiet = Dependencies::default();
    assert_eq!(quiet.changed(&Dependencies::default()), None);
    assert_eq!(quiet.changed(&refuted(&first)), Some("removal_odds_changed"));
    // A pass that could not rebuild the model is not repeated for the same
    // laws, nor when the evidence returns to them; the next laws are tested.
    assert_eq!(refuted(&first).changed(&refuted(&first)), None);
    assert_eq!(refuted(&first).changed(&quiet), None);
    assert_eq!(refuted(&first).changed(&refuted(&second)), Some("removal_odds_changed"));
}

#[test]
fn only_the_sign_of_wealth_is_a_solve_input() {
    let at = |wealth_positive| Dependencies { wealth_positive, ..Dependencies::default() };
    assert_eq!(at(true).changed(&at(true)), None);
    assert_eq!(at(true).changed(&at(false)), Some("operating_wealth"));
    assert_eq!(at(false).changed(&at(true)), Some("operating_wealth"));
}

/// What the reference in force can do for the fast path at the current cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reference {
    /// Applicable at the current facts and not yet due for renewal.
    Serving,
    /// Applicable and within the measured lead for solving and delivery.
    RenewalDue,
    /// None installed, or the installed one does not apply here: outside
    /// its validity, or the current facts (Funding window or rate, funded
    /// inventory lattice) left the domain it priced.
    Unserved,
}

impl Reference {
    fn name(self) -> &'static str {
        match self {
            Self::Serving => "serving",
            Self::RenewalDue => "renewal_due",
            Self::Unserved => "unserved",
        }
    }

    fn of(control: &ControlSnapshot, state: &State, lead_ns: u64) -> Self {
        if control.renewal_due(state.clock_ns, lead_ns) {
            Self::RenewalDue
        } else {
            Self::Serving
        }
    }

    /// The installed control, or else a release that is in publication
    /// order, applies at the current facts and only waits for the lifecycle
    /// to install it: solving again would not install it sooner.
    fn at(state: &State, installed: &Result<&ControlSnapshot>, release: Option<&Publication>, lead_ns: u64) -> Self {
        let installed = installed.as_ref().map_or(Self::Unserved, |control| Self::of(control, state, lead_ns));
        if installed == Self::Serving {
            return installed;
        }
        Self::pending(state, release).map_or(installed, |snapshot| Self::of(snapshot, state, lead_ns))
    }

    fn pending<'a>(state: &State, release: Option<&'a Publication>) -> Option<&'a ControlSnapshot> {
        let release = release?;
        let snapshot = release.snapshot.as_deref()?;
        if state.control.as_deref() == Some(snapshot) { return None; }
        release.applicable_snapshot(state)
    }
}

/// The last pass started: its cut, its inputs and what the reference could
/// serve then.
struct Solved {
    cut: (u64, [u8; 32]),
    dependencies: Dependencies,
    reference: Reference,
}

/// When the background solver ran and what the fast path had meanwhile, for
/// the operator: the measured quantities behind "the next control installs
/// before the one in force ends".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReferenceStatus {
    /// What the reference in force can serve at the last judged cut:
    /// `serving`, `renewal_due` or `unserved`.
    pub state: Option<String>,
    /// Why no installed control applies, while none does.
    pub unserved_reason: Option<String>,
    /// Confirmed cuts at which the need for a pass was judged, those at
    /// which none was needed, and the observation-thread time of judging.
    pub judged_cuts: u64,
    pub passes_not_needed: u64,
    pub judge_total_ns: u64,
    pub judge_maximum_ns: u64,
    /// Passes started, by what made them due: `first`, a changed input by
    /// its name, `unreleased_model`, `ordering`, `renewal`, `price_domain`, `unserved`, `awaited_input`.
    pub passes_started: BTreeMap<String, u64>,
    /// Core time with no applicable installed control at judged cuts.
    pub unserved_episodes: u64,
    pub unserved_total_ns: u64,
    pub longest_unserved_ns: u64,
    /// Core time at which the current episode began.
    pub unserved_since_ns: Option<u64>,
    /// Renewal passes started, and the time the reference in force still
    /// covered when each started.
    pub renewals_started: u64,
    pub last_renewal_lead_ns: Option<u64>,
    pub minimum_renewal_lead_ns: Option<u64>,
    /// Wall time of the renewal passes that returned.
    pub last_renewal_pass_ns: Option<u64>,
    pub maximum_renewal_pass_ns: u64,
    /// Installed controls that replaced an earlier one, and the time the
    /// earlier one still covered at that moment (negative: it had ended).
    pub handovers: u64,
    pub handovers_after_end: u64,
    pub last_handover_margin_ns: Option<i64>,
    pub minimum_handover_margin_ns: Option<i64>,
}

struct SolveJob {
    started: Instant,
    spread: Option<i64>,
    statistics: LearnerState,
    incumbent: Option<MarketCandidate>,
    review_at_ns: Option<u64>,
    official_mark: public_learner::official_mark::Learning,
    /// The published public FIFO service law, read at the cut of the
    /// Official Mark snapshot above. Without evidence it is the structural
    /// prior (`strength: None`, no cells), never absent. Not a solve
    /// dependency: a closed time block changes it a little, and whether that
    /// is worth a refresh is the evidence-driven refresh rule's call.
    public_service: mm_core::control::model::PublicServiceLaw,
    memory_continuity_interrupted: bool,
}

enum Outcome {
    Fit(u64, Result<Scored>),
    Solved {
        generation: u64,
        publication: Result<Option<Arc<Publication>>>,
        refusal: Option<String>,
        awaits: Option<Awaits>,
        /// Wall and CPU time of the pass on the learning thread, and whether
        /// it was stopped for a resource.
        measured: background::Measured,
        /// `QuotePublisher::laws_evaluated` after the pass.
        laws_evaluated: Option<super::learner::EvaluatedLaws>,
        /// `QuotePublisher::unreleased_model` after the pass.
        unreleased_model: Option<String>,
        renewal_deferred_candidate: bool,
        /// The command outcome counts this solve reconciled on its copy of
        /// the statistics of this learning generation.
        reconciliation: Option<CommandReconciliation>,
        /// The lots the disposal depth law must track (#407 K4/K6).
        exit_depth_required: Option<usize>,
        /// Canonical-state measurements from the final release.
        release_metrics: Option<mm_core::engine::ReleaseMetrics>,
    },
}

/// The latest operator status, written by the learning thread. Only the
/// newest is kept: a long solve never queues older ones behind it.
type StatusSlot = Arc<Mutex<Option<(PathBuf, Vec<u8>)>>>;

fn work(
    public_only: bool,
    config: Arc<ConfigFile>,
    jobs: mpsc::Receiver<Job>,
    outcomes: mpsc::Sender<Control>,
    flow: Arc<Flow>,
    status: StatusSlot,
) {
    // Lower scheduling priority without requiring an idle host.
    background::enter_learning_thread();
    let mut thread = LearningThread {
        public_only,
        status_path: crate::daemon::state_dir(&config).join(super::learner::STATUS_FILE),
        config, outcomes, flow, status,
        solver: QuotePublisher::default(),
        solver_generation: 0,
        stopped: false,
    };
    // Jobs taken off the channel while a fit was running and not served
    // inside it: they run next, in the order they came.
    let mut deferred = std::collections::VecDeque::new();
    let mut reclaimed_at = None;
    let mut was_pressured = false;
    while !thread.stopped && !thread.flow.stopped.load(Ordering::Acquire) {
        // Waiting indefinitely here deadlocks reclamation when memory
        // pressure itself prevents the observer from submitting new jobs.
        let sample = super::resource_pressure::samples();
        let pressured = super::resource_pressure::host_shortage()
            == Some(background::Shortage::Memory);
        if reclaimed_at != Some(sample)
            && (super::resource_pressure::take_reclaim_request() || (pressured && !was_pressured))
        {

            // SAFETY: glibc releases only unused heap pages. Run outside
            // the admission lock, off the execution and protection paths.
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            unsafe { libc::malloc_trim(0); }
            reclaimed_at = Some(sample);
        }
        was_pressured = pressured;
        let job = match deferred.pop_front() {
            Some(job) => job,
            None => match jobs.recv_timeout(super::resource_pressure::OBSERVATION_INTERVAL) {
                Ok(job) => job,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            },
        };
        match job {
            Job::Fit(generation, fit) => {
                let flow = Arc::clone(&thread.flow);
                if !background::admit_fit(
                    || flow.stopped.load(Ordering::Acquire)
                        || fit.cancelled.load(Ordering::Acquire), fit.deadline,
                ) {
                    if thread.flow.stopped.load(Ordering::Acquire) { return; }
                    thread.deliver(Outcome::Fit(generation, Err("public fit expired before admission".into())));
                    continue;
                };
                let mut unit = background::Unit::begin(Kind::PublicFit);
                // Between objective evaluations a waiting control solve
                // (and status write) runs at once instead of waiting out
                // the whole fit: its pass is timed from when it was
                // requested. The fit's search state stays where it is and
                // continues after it; its own measured cost excludes it.
                let fitted = fit.run(&mut || serve_waiting(&jobs, &mut thread, Some(&mut unit), &mut deferred));
                drop(unit);
                thread.deliver(Outcome::Fit(generation, fitted));
            }
            job => thread.serve(job),
        }
    }
}

/// Serve every control solve and status write waiting on the channel,
/// outside `unit`'s measured cost; keep any other job for after it.
fn serve_waiting(
    jobs: &mpsc::Receiver<Job>, thread: &mut LearningThread, unit: Option<&mut background::Unit>,
    deferred: &mut std::collections::VecDeque<Job>,
) {
    // An outcome may immediately cause another solve. Bound this turn
    // so a continuous stream of renewals cannot starve the public fit.
    if let Ok(job) = jobs.try_recv() {
        match job {
            Job::Solve(..) | Job::Status => match unit {
                Some(unit) => unit.exclude(|| thread.serve(job)),
                None => thread.serve(job),
            },
            other => deferred.push_back(other),
        }
    }
}

/// The learning thread's own state: the solver it keeps across passes of
/// one learning generation and where its results go.
struct LearningThread {
    public_only: bool,
    config: Arc<ConfigFile>,
    outcomes: mpsc::Sender<Control>,
    flow: Arc<Flow>,
    status: StatusSlot,
    status_path: PathBuf,
    solver: QuotePublisher,
    solver_generation: u64,
    /// The service side has gone: no outcome can be delivered.
    stopped: bool,
}

impl LearningThread {
    /// Run a control solve or a status write.
    fn serve(&mut self, job: Job) {
        match job {
            Job::Solve(generation, job) => {
                let unit = background::Unit::begin(Kind::ControlSolve);
                if self.solver_generation != generation {
                    self.solver = QuotePublisher::default();
                    self.solver_generation = generation;
                }
                let solver = &mut self.solver;
                let SolveJob { started, mut statistics, spread, incumbent, review_at_ns, official_mark, public_service, memory_continuity_interrupted } = *job;
                let publication = solver.solve(
                    self.public_only, &self.config, &mut statistics, spread, incumbent.as_ref(), review_at_ns, &official_mark, public_service,
                    memory_continuity_interrupted, started, self.flow.renewal_lead_ns.load(Ordering::Acquire),
                    self.flow.publication_reserve_ns.load(Ordering::Relaxed),
                );
                let measured = unit.end();
                let outcome = Outcome::Solved {
                    generation,
                    awaits: publication.as_ref().ok().and(solver.awaits()),
                    publication,
                    refusal: statistics.last_refusal().map(str::to_owned),
                    measured,
                    laws_evaluated: solver.laws_evaluated(),
                    unreleased_model: solver.unreleased_model().map(str::to_owned),
                    renewal_deferred_candidate: solver.renewal_deferred_candidate(),
                    reconciliation: solver.take_reconciliation(),
                    exit_depth_required: solver.take_exit_depth_required(),
                    release_metrics: solver.take_release_metrics(),
                };
                self.deliver(outcome);
            }
            Job::Status => {
                let latest = self.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
                // Operator status only: a failed write leaves the older file.
                if let Some((path, bytes)) = latest {
                    self.publish_status(&path, &bytes);
                }
            }
            Job::Fit(..) => unreachable!("fits run on the learning loop"),
        }
    }

    /// Hand an outcome to the service and write the solver's pending status.
    fn deliver(&mut self, outcome: Outcome) {
        if self.outcomes.send(Control::Outcome(outcome)).is_err() {
            self.stopped = true;
            return;
        }
        self.flow.wake();
        match self.solver.pending_status.take() {
            Some(Ok(bytes)) => self.publish_status(&self.status_path, &bytes),
            Some(Err(_)) => { self.flow.status_errors.fetch_add(1, Ordering::Relaxed); }
            None => {}
        }
    }

    fn publish_status(&self, path: &std::path::Path, bytes: &[u8]) {
        let _unit = background::Unit::begin(Kind::LearningStatus);
        if super::learner::publish_bytes(path, bytes).is_err() {
            self.flow.status_errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// What the lifecycle reports about learning.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LearningStatus {
    pub status_errors: u64,
    pub dropped_background_notes: u64,
    pub formed: String,
    pub formation_ns: u64,
    /// The reconciliation of the command outcome counts (Post rejections,
    /// amend terminations) with every command the Core state retains, made
    /// once after the statistics were formed: what they held, what the
    /// retained commands give, and what those commands cannot give.
    pub commands: Option<CommandReconciliation>,
    pub failure: Option<String>,
    /// Observation failures after which the statistics were formed again at
    /// the Core head (starting at the live cut), and the last such
    /// failure.
    pub resynchronizations: u64,
    pub last_resynchronized_failure: Option<String>,
    pub fit_running: bool,
    pub study_fit: Option<serde_json::Value>,
    pub solve_running: bool,
    pub solves: u64,
    pub solve_failures: u64,
    pub last_solve_error: Option<String>,
    /// What the last solve's refusal waits for, if no later cut alone can
    /// change it (`MarketLaw`, `PriceResponse`).
    pub solve_awaits: Option<String>,
    pub cost: LearningCost,
    /// Host capacity, background CPU, deferrals and their causes. The wall
    /// and CPU time of the control solve are `kinds.control_solve` there.
    pub background: BackgroundStatus,
    /// When the control solver ran, and what served the fast path meanwhile.
    pub reference: ReferenceStatus,
    /// Coverage at solve time, bound to the offered snapshot, or to the
    /// installed snapshot when a model-only publication leaves it in force.
    pub release_metrics_snapshot_sha256: Option<String>,
    pub release_metrics: Option<mm_core::engine::ReleaseMetrics>,
}


/// The control solve requests the host has not started, and what the next
/// one is admitted against. A request is a cut at which a pass is due (an
/// input changed, or the reference needs its successor) and cannot start
/// yet: a newer such cut replaces an unstarted one (the statistics behind it
/// are observed either way), so at most one is ever pending.
#[derive(Default)]
struct SolveRequests {
    /// Sequence of the pending request's cut and when the oldest request
    /// it replaced became due (`background::elapsed_ns`).
    pending: Option<(u64, u64)>,
    merged: u64,
    /// The causes of the current deferral episode, in order of appearance.
    deferred_by: Vec<Shortage>,
    /// Changes for the run log, taken by the observation thread's report.
    notes: VecDeque<String>,
}

impl SolveRequests {
    /// A solve is due at the cut `sequence` and has not started.
    fn pend(&mut self, sequence: u64) {
        match &mut self.pending {
            Some((pending, _)) if *pending == sequence => {}
            Some((pending, _)) => {
                *pending = sequence;
                self.merged += 1;
            }
            None => self.pending = Some((sequence, background::elapsed_ns())),
        }
    }

    fn defer(&mut self, sequence: u64, cause: Shortage) {
        self.pend(sequence);
        background::note_deferred(Kind::ControlSolve, cause);
        if !self.deferred_by.contains(&cause) {
            if self.deferred_by.is_empty() {
                self.notes.push_back(format!(
                    "background control solve deferred: {} ({}); the published reference serves until its own validity ends",
                    cause.name(), background::describe(),
                ));
            }
            self.deferred_by.push(cause);
        }
    }

    /// The request is no longer due or its cut is no longer eligible.
    fn lapse(&mut self) {
        if self.pending.take().is_none() {
            return;
        }
        background::note_admitted(Kind::ControlSolve);
        if !self.deferred_by.is_empty() {
            let causes = std::mem::take(&mut self.deferred_by).into_iter().map(Shortage::name).collect::<Vec<_>>();
            self.notes.push_back(format!(
                "background control solve deferred by {} is no longer due at the current cut",
                causes.join(", "),
            ));
        }
    }

    fn start(&mut self) {
        background::note_admitted(Kind::ControlSolve);
        let waited_ns = self.pending.take().map(|(_, since)| background::elapsed_ns().saturating_sub(since));
        if !self.deferred_by.is_empty() {
            let causes = std::mem::take(&mut self.deferred_by).into_iter().map(Shortage::name).collect::<Vec<_>>();
            self.notes.push_back(format!(
                "background control solve started after {} ms deferred by {}",
                waited_ns.map_or(0, |waited| waited / 1_000_000), causes.join(", "),
            ));
        }
    }
}

/// What the observation thread reports to the lifecycle after a pass.
#[derive(Default)]
struct Report {
    through: u64,
    /// The learning status but for the live backlog,
    /// which the event thread reads from `Flow`.
    status: LearningStatus,
    /// Why the last pass could not start or collect background work.
    refusal: Option<String>,
    latest: Option<Arc<Publication>>,
}

/// The observation thread's state: the statistics, its copy of the Core
/// state at the cut they stand at, and the background work it starts.
struct Driver {
    public_only: bool,
    config: Arc<ConfigFile>,
    /// The public learner identity of this configuration.
    contract: String,
    learning: Learning,
    follower: Follower,
    /// Incremented when the statistics are formed again; work started on
    /// earlier statistics is dropped.
    generation: u64,
    jobs: mpsc::Sender<Job>,
    status_slot: StatusSlot,
    solving: bool,
    /// The running or last pass. The next one starts when an input changed
    /// since its start, or when the reference in force needs a successor
    /// (renewal due, or it does not apply) and the cut has advanced.
    solved: Option<Solved>,
    /// What the last pass waits for: while it holds, a later cut is no
    /// reason for another pass; a changed input or reference is.
    awaiting: Option<Awaits>,
    /// `QuotePublisher::laws_evaluated` after the last pass.
    laws_evaluated: Option<super::learner::EvaluatedLaws>,
    /// `QuotePublisher::unreleased_model` after the last pass, and the one a
    /// pass has already been started for.
    unreleased_model: Option<String>,
    unreleased_model_tried: Option<String>,
    /// Whether the running pass was started as a renewal.
    renewing: bool,
    /// The installed control last seen (active publication cut and end).
    watched_control: Option<(u64, u64)>,
    requests: SolveRequests,
    status_written: Option<Instant>,
    status: LearningStatus,
    latest: Option<Arc<Publication>>,
    flow: Arc<Flow>,
}

/// The learning host the lifecycle drives at the quiet point of each turn:
/// the event thread's end of the observation thread.
pub(crate) struct Host {
    control: mpsc::Sender<Control>,
    flow: Arc<Flow>,
    report: Arc<Report>,
    backlog_maximum: (u64, u64),
    alarm: Option<String>,
    /// The host observation `status.background` was last filled at.
    background_sample: Option<u64>,
    calibration_budget_retry: Option<(u32, Instant)>,
    status: LearningStatus,
}

impl Driver {
    /// Record what the fast path is served by at this cut: time without an
    /// applicable installed control, and how much of the earlier control was
    /// left when a newer one was installed.
    fn watch(
        reported: &mut ReferenceStatus, watched_control: &mut Option<(u64, u64)>, notes: &mut VecDeque<String>,
        solving: bool, state: &State, installed: &Result<&ControlSnapshot>, reference: Reference,
    ) {
        let now_ns = state.clock_ns;
        if reported.state.as_deref() != Some(reference.name()) {
            reported.state = Some(reference.name().to_owned());
        }
        let control = state.control.as_deref()
            .map(|control| (control.published_at_ns, control.valid_until_ns));
        if let Some(current) = control
            && *watched_control != Some(current)
        {
            if let Some((_, earlier_end_ns)) = *watched_control {
                let margin_ns = i64::try_from(i128::from(earlier_end_ns) - i128::from(now_ns)).unwrap_or(i64::MIN);
                reported.handovers += 1;
                reported.handovers_after_end += u64::from(margin_ns < 0);
                reported.last_handover_margin_ns = Some(margin_ns);
                reported.minimum_handover_margin_ns =
                    Some(reported.minimum_handover_margin_ns.map_or(margin_ns, |least| least.min(margin_ns)));
            }
            *watched_control = Some(current);
        }
        match (installed, reported.unserved_since_ns) {
            (Err(reason), None) => {
                reported.unserved_since_ns = Some(now_ns);
                reported.unserved_episodes += 1;
                reported.unserved_reason = Some(reason.clone());
                notes.push_back(format!(
                    "no applicable control snapshot: {reason}; background solve {}",
                    if solving { "running" } else { "due at this cut" },
                ));
            }
            (Err(reason), Some(_)) => {
                if reported.unserved_reason.as_deref() != Some(reason.as_str()) {
                    reported.unserved_reason = Some(reason.clone());
                }
            }
            (Ok(_), Some(since_ns)) => {
                let lasted_ns = now_ns.saturating_sub(since_ns);
                reported.unserved_since_ns = None;
                reported.unserved_reason = None;
                reported.unserved_total_ns = reported.unserved_total_ns.saturating_add(lasted_ns);
                reported.longest_unserved_ns = reported.longest_unserved_ns.max(lasted_ns);
                notes.push_back(format!(
                    "control snapshot applicable again after {} ms without one", lasted_ns / 1_000_000,
                ));
            }
            (Ok(_), None) => {}
        }
    }

    /// Whether the waiting refusal still describes what the next solve
    /// could change: the model release it made is installed (or restates
    /// the installed economic law), so only its dependencies remain.
    fn awaiting_holds(&self, awaits: Awaits, state: &State) -> bool {
        match awaits {
            Awaits::MarketLaw => state.model.is_none() && self.learning.public.incumbent().is_none(),
            Awaits::Installation { state_cut, wal_cut } => {
                state.model.is_none() && state.model_fault.is_none()
                    && state.session_settled() && state.ledger.missing_fees() == 0
                    && !self.learning.control.memory_interrupted()
                    && state.public_prints.covers_publication(state_cut, wal_cut, self.follower.cut().0)
                    && self.latest.as_ref().is_some_and(|release|
                        release.snapshot.is_none() && state.clock_ns < release.model.review_at_ns)
            }
            Awaits::MarketMemory => state.market.as_ref().is_none_or(|m| m.degraded.is_some())
                && state.control.is_none() && state.ledger.position == 0
                && state.active_orders().len() == 0 && state.pending_commands().next().is_none(),
            Awaits::PriceResponse | Awaits::PriceResponseEvents => {
                let installed = state.market.as_ref().map(|market| market.model_sha256.as_str());
                installed.is_some()
                    && state.model_cuts_verified()
                    && self.latest.as_ref().is_none_or(|release| {
                        installed == Some(release.model_sha256.as_str())
                            || state.model.as_deref().is_some_and(|model| release.model.same_economic_law(model))
                    })
            }
        }
    }

    fn take(&mut self, record: Record) -> bool {
        self.flow.dequeued.fetch_add(record.charge_bytes, Ordering::Release);
        let Record { sequence, hash, event, after, .. } = record;
        let previous = self.follower.cut().0;
        if sequence <= previous { return false; }
        // After an actual overflow nothing up to the last dropped record
        // can reach a publishable cut (Host::tick fences that prefix).
        // Release its charged bytes above. Adopt the first later state via
        // the ordinary discontinuity path below, never as a contiguous event.
        if self.public_only && sequence <= self.flow.last_gap.load(Ordering::Acquire) {
            self.learning.cost.discarded_gap_prefix += 1;
            return false;
        }
        if let Some(before) = self.follower.adopt(sequence, hash, Arc::clone(&after)) {
            self.learning.observe(sequence, hash, &before, &event, &after, &self.contract);
        } else {
            let dropped = self.flow.last_gap.load(Ordering::Acquire);
            let reason = if dropped > previous && dropped < sequence {
                "local learner queue overflow"
            } else { "unverified learner sequence or chain" };
            self.learning.failure = Some(format!("{reason} after {previous}, next {sequence}"));
            self.follower = Follower::at(Arc::clone(&after), (sequence, hash));
        }
        self.flow.cut_clock_ns.store(after.clock_ns, Ordering::Relaxed);
        self.flow.cut.store(sequence, Ordering::Release);
        self.reset_failed_learning();
        true
    }

    /// Finished work of the learning thread.
    fn outcome(&mut self, outcome: Outcome) -> Result<()> {
        match outcome {
            Outcome::Fit(generation, outcome) => {
                // A fit of statistics since formed again has no adoption state.
                if generation != self.generation {
                    return Ok(());
                }
                self.learning.public.adopt(outcome);
            }
            Outcome::Solved {
                generation, publication, refusal, awaits, measured,
                laws_evaluated, unreleased_model, renewal_deferred_candidate, reconciliation, exit_depth_required, release_metrics,
            } => {
                self.solving = false;
                if generation != self.generation || self.learning.failure.is_some() {
                    self.renewing = false;
                    return Ok(());
                }
                self.status.solves += 1;
                self.status.solve_awaits = awaits.map(|awaits| format!("{awaits:?}"));
                self.awaiting = awaits.filter(|_| self.solved.is_some());
                // The pass consumed the refutation it was started on if its
                // model now stands on later counts; a model it could not
                // rebuild leaves the refutation as it was judged.
                if self.laws_evaluated != laws_evaluated && let Some(last) = &mut self.solved {
                    last.dependencies.laws_refuted = None;
                }
                self.laws_evaluated = laws_evaluated;
                self.unreleased_model = unreleased_model;
                if renewal_deferred_candidate && self.unreleased_model.is_some() {
                    // This pass read the predecessor, so its refusal is not
                    // evidence against attempting the ready successor.
                    self.unreleased_model_tried = None;
                    self.awaiting = None;
                    self.status.solve_awaits = None;
                }
                if std::mem::take(&mut self.renewing) {
                    let wall_ns = u64::try_from(measured.wall.as_nanos()).unwrap_or(u64::MAX);
                    self.status.reference.last_renewal_pass_ns = Some(wall_ns);
                    self.status.reference.maximum_renewal_pass_ns =
                        self.status.reference.maximum_renewal_pass_ns.max(wall_ns);
                }
                self.learning.control.note_refusal(refusal);
                // The disposal depth law observes on these statistics, not
                // on the solve's copy: the funded domain it needs comes back.
                // The refresh of the release in force, once per pass: the
                // lifecycle writes it into its per-solve run log record.
                if let Ok(offered) = &publication {
                    let digest = offered.as_ref().and_then(|p| p.snapshot_sha256.as_ref());
                    if let (Some(metrics), Some(key)) = (release_metrics, digest) {
                        self.status.release_metrics = Some(metrics);
                        self.status.release_metrics_snapshot_sha256 = Some(key.clone());
                    } else if let Some(key) = &self.status.release_metrics_snapshot_sha256 {
                        // A failed attempt does not replace a release. Keep
                        // coverage only for the same offered or installed table.
                        let retained = digest.map_or_else(
                            || {
                                let state = self.follower.state();
                                state.applicable_installed_control(state.clock_ns)
                                    .and_then(|control| control.sha256()).is_ok_and(|sha| sha == *key)
                            },
                            |sha| sha == key,
                        );
                        if !retained {
                            self.status.release_metrics = None;
                            self.status.release_metrics_snapshot_sha256 = None;
                        }
                    }
                }
                if let Some(lots) = exit_depth_required {
                    self.learning.control.require_exit_depth(lots);
                }
                if let Some(reconciliation) = reconciliation.filter(|_| self.learning.failure.is_none()) {
                    self.learning.control.reconcile_commands(&reconciliation);
                    self.status.commands = Some(reconciliation);
                }
                match publication {
                    Ok(Some(publication)) => {
                        self.latest = Some(publication);
                        self.status.last_solve_error = None;
                    }
                    Ok(None) => {
                        self.latest = None;
                        self.status.last_solve_error = None;
                    }
                    Err(reason) => {
                        self.status.solve_failures += 1;
                        self.status.last_solve_error = Some(reason);
                    }
                }
            }
        }
        Ok(())
    }

    // A gap breaks the observation law. Use the live state only as the
    // next observation's starting point. Never score the missing interval.
    fn reset_failed_learning(&mut self) {
        let Some(reason) = self.learning.failure.clone() else { return };
        let cut = self.follower.cut();
        let Ok(mut fresh) = Learning::new(Arc::clone(&self.config)) else {
            self.flow.stopped.store(true, Ordering::Release);
            return;
        };
        fresh.control.carry_measurements(&self.learning.control);
        fresh.cost = self.learning.cost;
        fresh.control.begin_live(cut);
        fresh.public.reached(cut);
        fresh.started_at = cut.0;
        self.learning = fresh;
        self.generation += 1;
        self.latest = None;
        self.status.solve_awaits = None;
        self.status.release_metrics = None;
        self.status.release_metrics_snapshot_sha256 = None;
        self.solved = None;
        self.awaiting = None;
        self.laws_evaluated = None;
        self.unreleased_model = None;
        self.unreleased_model_tried = None;
        self.status.resynchronizations += 1;
        self.status.formed = format!("fresh live learning at {}", cut.0);
        self.status.commands = None;
        self.status.last_resynchronized_failure = Some(reason.clone());
        self.flow.alarm(format!("{reason}; {}", self.status.formed));
    }

    /// Start what is due at the cut the statistics stand at.
    fn start_due(&mut self) -> Result<()> {
        if self.learning.failure.is_none() {
            if let Some(fit) = self.learning.ready_fit.take() {
                let fit = (*fit).with_budget();
                self.jobs.send(Job::Fit(self.generation, fit)).map_err(|_| "learning thread stopped")?;
            }
        }
        self.start_control()
    }

    // On recovery of host resources retry only the outstanding request.
    // Repeating the public fit or scoring an unchanged receipt is invalid.
    fn start_control(&mut self) -> Result<()> {
        // The continuation and its release stand at a cut with a confirmed
        // position and granted account health: the solve waits for one. The
        // statistics and the Core state are those of the same cut, the
        // follower's; a solve never reads a later state than its statistics.
        // The need for a pass is judged here, on this thread, once per pass
        // over the records: never on the event thread.
        let state = Arc::clone(self.follower.state());
        // A public model cut has no account continuation to solve. Its
        // session was admitted by BeginPublicStudy without an operating mandate.
        let eligible = if self.public_only {
            // Before the first law, only observation and fitting can advance
            // the study. Keep both running without building empty solve jobs.
            state.public_study() && (state.model.is_some() || self.learning.public.incumbent().is_some())
        } else {
            state.position_confirmed && state.health.is_some()
        };
        // An empty, flat epoch cannot form a release through a known
        // trade gap. Observation and independent protection keep running.
        let cold_gap = state.model.is_none() && state.session_settled()
            && state.ledger.missing_fees() == 0 && state.has_model_input_gap();
        if self.learning.failure.is_none() && eligible && !cold_gap
            && let Some(cut) = self.learning.control.observed()
            && cut == self.follower.cut()
        {
            let judging = Instant::now();
            let now_ns = state.clock_ns;
            // A held release is not dropped at its model's review time: the
            // review bounds no use, and the release's own H is checked at
            // installation.
            let dependencies = Dependencies::at(
                &state, &self.learning, self.laws_evaluated.as_ref(), self.latest.as_deref(), self.public_only,
            )?;
            let (reference, installed) = if self.public_only {
                (Reference::Unserved, None)
            } else {
                let installed = state.applicable_installed_control(now_ns);
                let lead_ns = self.flow.renewal_lead_ns.load(Ordering::Acquire);
                let reference = Reference::at(&state, &installed, self.latest.as_deref(), lead_ns);
                Self::watch(
                    &mut self.status.reference, &mut self.watched_control, &mut self.requests.notes, self.solving,
                    &state, &installed, reference,
                );
                (reference, installed.ok())
            };
            // What makes a pass due. An input the last pass did not read at
            // its value now; a newer model the solver holds without a control
            // of its own (once per model: the renewal put the bundle in force
            // first); or a reference that needs its successor, at each newer
            // cut until one is installed. While a refusal waits for an input
            // (`Awaits`), a newer cut alone cannot change it.
            let awaiting = self.awaiting.is_some_and(|awaits| self.awaiting_holds(awaits, &state));
            let trigger = match &self.solved {
                None => Some("first"),
                // A measured own command can identify a required clock
                // even when a previous solve was waiting on public inputs.
                Some(last) if dependencies.execution.as_ref().zip(last.dependencies.execution.as_ref())
                    .is_some_and(|(new, old)| new.commands != old.commands || new.channel_samples != old.channel_samples)
                    && state.model.as_ref().is_some_and(|m| !m.placement_evidence()) =>
                    Some("placement_clock"),
                Some(_) if awaiting && self.awaiting == Some(Awaits::MarketLaw) => None,
                // No private event can release a study wait. New public
                // attribution and a scored fit must reach the solver even
                // while the previous publication is still being installed.
                Some(last) if self.public_only && last.dependencies.impact_evidence != dependencies.impact_evidence =>
                    Some("trade_attribution"),
                Some(last) if self.public_only && last.dependencies.incumbent != dependencies.incumbent =>
                    Some("market_law"),
                Some(last) if awaiting && matches!(self.awaiting, Some(Awaits::Installation { .. })) => {
                    // A changed basis or a new execution obligation matters.
                    // BBO churn alone cannot install the pending publication.
                    (last.dependencies.incumbent != dependencies.incumbent
                        || last.dependencies.order_root != dependencies.order_root
                        || last.dependencies.booked_trades != dependencies.booked_trades
                        || last.dependencies.execution != dependencies.execution
                        || last.dependencies.newly_refuted(&dependencies).is_some()
                        || (!last.dependencies.candidate_stays && dependencies.candidate_stays))
                        .then_some("awaited_input")
                }
                // Recovery can reform the same memory basis between two
                // observations. A price-response wait must not suppress
                // the one solve that renews its prehistory evidence.
                Some(last) if awaiting && last.dependencies.installed_parameters != dependencies.installed_parameters =>
                    Some("applied_parameters"),
                Some(last) if awaiting && last.dependencies.incumbent != dependencies.incumbent
                    && dependencies.candidate_stays => Some("market_law"),
                Some(last) if awaiting && last.dependencies.memory_formation != dependencies.memory_formation =>
                    Some("memory_formation"),
                // A new private booking can change the required inventory
                // domain even while the preceding root awaits public data.
                Some(last) if awaiting && last.dependencies.booked_trades != dependencies.booked_trades =>
                    Some("booked_trades"),
                Some(last) if awaiting && last.dependencies.order_root != dependencies.order_root =>
                    Some("order_obligations"),
                Some(last) if awaiting && !last.dependencies.candidate_stays && dependencies.candidate_stays =>
                    Some("candidate_stays"),
                // A refusal that only a new attributed trade can answer is
                // not retried on every parameter, wealth or Mark change: each
                // retry was a full pass reaching the same refusal.
                Some(last) if awaiting && self.awaiting == Some(Awaits::MarketMemory) =>
                    (last.reference != reference || last.dependencies.last_print_id != dependencies.last_print_id
                        || last.dependencies.incumbent != dependencies.incumbent
                        || last.dependencies.model_available != dependencies.model_available
                        || last.dependencies.impact_evidence != dependencies.impact_evidence)
                        .then_some("awaited_input"),
                Some(last) if awaiting && self.awaiting == Some(Awaits::PriceResponseEvents) =>
                    (last.reference != reference || last.dependencies.impact_evidence != dependencies.impact_evidence)
                        .then_some("awaited_input"),
                Some(last) => last.dependencies.changed(&dependencies)
                    .or_else(|| (awaiting && (last.reference != reference ||
                        self.awaiting == Some(Awaits::PriceResponse)
                            && last.dependencies.mark_receipt != dependencies.mark_receipt)).then_some("awaited_input"))
                    .or_else(|| (!awaiting && self.unreleased_model.is_some()
                        && self.unreleased_model != self.unreleased_model_tried).then_some("unreleased_model"))
                    .or_else(|| (!awaiting && last.cut != cut).then(|| match reference {
                        Reference::Serving => None,
                        Reference::RenewalDue => Some("renewal"),
                        // A study never requests an inventory reference.
                        // Market-law and impact changes above still wake it.
                        Reference::Unserved if self.public_only => None,
                        Reference::Unserved => Some("unserved"),
                    }).flatten()),
            };
            if self.solving {
                // The running pass answers its own cut. Only an input that
                // changed since it started is a new request; it waits, one
                // request replaced by each newer one, for the pass to return.
                if self.solved.as_ref().is_some_and(|last| last.dependencies.changed(&dependencies).is_some()) {
                    self.requests.pend(cut.0);
                }
            } else if let Some(trigger) = trigger {
                if let Some(cause) = background::shortage() {
                    // Nothing is copied or queued: the statistics keep observing
                    // and the next pass judges the then newest cut. The
                    // reference in force serves until its own validity ends.
                    self.requests.defer(cut.0, cause);
                } else {
                    self.requests.start();
                    *self.status.reference.passes_started.entry(trigger.to_owned()).or_default() += 1;
                    self.renewing = trigger == "renewal";
                    if self.renewing && let Some(control) = installed {
                        let lead_ns = control.valid_until_ns.saturating_sub(now_ns);
                        let reported = &mut self.status.reference;
                        reported.renewals_started += 1;
                        reported.last_renewal_lead_ns = Some(lead_ns);
                        reported.minimum_renewal_lead_ns =
                            Some(reported.minimum_renewal_lead_ns.map_or(lead_ns, |least| least.min(lead_ns)));
                        if reported.last_renewal_pass_ns.is_some_and(|pass_ns| pass_ns >= lead_ns) {
                            self.requests.notes.push_back(format!(
                                "control renewal started with {} ms of the reference in force left; the last renewal pass \
                                 took {} ms: the reference serves to its own end and is not extended",
                                lead_ns / 1_000_000, reported.last_renewal_pass_ns.unwrap_or(0) / 1_000_000,
                            ));
                        }
                    }
                    let (sequence, hash) = cut;
                    let started = Instant::now();
                    let official_mark = self.learning.public.official_mark()
                        .committed_at(CoreWatermark { sequence, chain_hash: mm_core::journal::hex(&hash) })?;
                    let job = SolveJob {
                        started,
                        spread: dependencies.spread(),
                        memory_continuity_interrupted: self.learning.control.take_memory_continuity_interrupted(),
                        statistics: self.learning.control.snapshot_at(Arc::clone(&state))?,
                        incumbent: self.learning.public.incumbent().cloned(),
                        review_at_ns: self.learning.public.review_at_ns(now_ns),
                        official_mark,
                        public_service: self.learning.public.public_service_law(&state,self.latest.as_ref().map(|p|p.model.value().as_ref())),
                    };
                    self.learning.note_snapshot(started);
                    self.jobs.send(Job::Solve(self.generation, Box::new(job))).map_err(|_| "learning thread stopped")?;
                    self.solving = true;
                    self.solved = Some(Solved {
                        cut, dependencies, reference,
                    });
                    self.unreleased_model_tried = self.unreleased_model.clone();
                    self.awaiting = None;
                }
            } else {
                self.requests.lapse();
                self.status.reference.passes_not_needed += 1;
            }
            let judged_ns = u64::try_from(judging.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let reported = &mut self.status.reference;
            reported.judged_cuts += 1;
            reported.judge_total_ns = reported.judge_total_ns.saturating_add(judged_ns);
            reported.judge_maximum_ns = reported.judge_maximum_ns.max(judged_ns);
        } else {
            self.requests.lapse();
        }
        if self.status_written.is_none_or(|at| at.elapsed() >= public_learner::STATUS_INTERVAL) {
            self.status_written = Some(Instant::now());
            let started = Instant::now();
            if self.public_only { self.status.study_fit = Some(self.learning.public.study_fit()); }
            let encoded = self.learning.public.status(&self.contract, self.learning.started_at);
            self.learning.note_status_encoding(started);
            if let Ok(bytes) = encoded {
                let path = crate::daemon::state_dir(&self.config).join(public_learner::STATUS);
                let previous = self.status_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                    .replace((path, bytes));
                // One wake-up per pending status: a slot already full has one queued.
                if previous.is_none() && self.jobs.send(Job::Status).is_err() {
                    self.flow.status_errors.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                self.flow.status_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Publish what the lifecycle reads.
    fn report(&mut self, refusal: Option<String>) {
        self.status.failure = self.learning.failure.clone();
        self.status.fit_running = self.learning.public.fit_running();
        self.status.solve_running = self.solving;
        self.status.cost = self.learning.cost;
        self.status.background.solve_requests_merged = self.requests.merged;
        self.flow.solve_pending_since_ns.store(
            self.requests.pending.map_or(0, |(_, since)| since.saturating_add(1)), Ordering::Release,
        );
        if !self.requests.notes.is_empty() {
            let mut queue = Flow::slot(&self.flow.notes);
            for note in self.requests.notes.drain(..) {
                if queue.len() >= self.config.runlog.queue_capacity {
                    queue.pop_front();
                    self.status.dropped_background_notes = self.status.dropped_background_notes.saturating_add(1);
                }
                queue.push_back(note);
            }
        }
        let report = Arc::new(Report { through: self.follower.cut().0, status: self.status.clone(), refusal, latest: self.latest.clone() });
        *Flow::slot(&self.flow.report) = report;

    }

    /// Follow the commit path. A pass covers the records committed when it
    /// began, from the live queue; then it starts
    /// what is due and reports, so a commit path that stays ahead still
    /// gets its publications, solves and reports at the cut reached. With
    /// nothing to do the thread sleeps until the event thread or the
    /// learning thread wakes it.
    fn run(mut self, records: mpsc::Receiver<Record>, control: mpsc::Receiver<Control>) {
        // This thread keeps the event thread's priority: it does the
        // observation the commit path did inline, and at a lower one a busy
        // solve would hold it back.
        loop {
            self.flow.notified.swap(false, Ordering::Acquire);
            if self.flow.stopped.load(Ordering::Acquire) { return; }
            let target = self.flow.head.load(Ordering::Acquire);
            let mut progressed = false;
            let mut refusal = None;
            loop {
                match control.try_recv() {
                    Ok(Control::Stop) | Err(mpsc::TryRecvError::Disconnected) => {
                        return;
                    }
                    Ok(Control::Outcome(outcome)) => {
                        progressed = true;
                        if let Err(reason) = self.outcome(outcome) {
                            refusal = Some(reason);
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            self.reset_failed_learning();
            while self.follower.cut().0 < target {
                let Ok(record) = records.try_recv() else { break };
                progressed |= self.take(record);
            }
            if self.follower.cut().0 < target
                || (self.public_only && self.follower.cut().0 < self.flow.last_gap.load(Ordering::Acquire))
            {
                // A gap may have arisen while draining the pass. A fit or
                // solve on its invalidated prefix can no longer be installed.
                // An overflow at the tail has no following record yet.
                // Do not publish an older result while waiting for a live cut.
                self.latest = None;
                self.report(None);
                background::observation_turn(None);
                if !self.flow.notified.load(Ordering::Acquire) { std::thread::park(); }
                continue;
            }
            let retry = !self.solving && !self.requests.deferred_by.is_empty()
                && self.learning.failure.is_none();
            if !progressed && (!retry || background::shortage().is_some()) {
                background::observation_turn(None);
                // A library call can consume a park token. Recheck the
                // persistent notification before blocking for new work.
                if !self.flow.notified.load(Ordering::Acquire) {
                    if retry {
                        std::thread::park_timeout(super::resource_pressure::OBSERVATION_INTERVAL);
                    } else {
                        std::thread::park();
                    }
                }
                continue;
            }
            let started = if progressed { self.start_due() } else { self.start_control() };
            if let Err(reason) = started {
                refusal = Some(reason);
                if !progressed { self.requests.lapse(); }
            }
            self.report(refusal);
            // The original target is already drained. Report records
            // committed during the pass, including publication work.
            let head = self.flow.head.load(Ordering::Acquire);
            background::observation_turn((self.follower.cut().0 < head).then(|| {
                self.flow.head_clock_ns.load(Ordering::Relaxed)
                    .saturating_sub(self.flow.cut_clock_ns.load(Ordering::Relaxed))
            }));
        }
    }
}

impl Drop for Host {
    /// The observation thread ends, and with it the learning thread, whose
    /// jobs only that thread sends.
    fn drop(&mut self) {
        self.flow.stopped.store(true, Ordering::Release);
        // A learning thread standing still for a backlog stops waiting.
        background::release_learning_thread();
        let _ = self.control.send(Control::Stop);
        self.flow.wake();
    }
}

impl Host {
    pub(super) fn note_publication_delivery(&self, publication: &Publication) {
        let elapsed = u64::try_from(publication.encoded_at.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let delivery = publication.encoding_ns.saturating_add(elapsed);
        self.flow.publication_reserve_ns.store(delivery, Ordering::Relaxed);
        if let Some(solve) = publication.solve_ns.filter(|&ns| ns > 0) {
            self.flow.renewal_lead_ns.store(solve.saturating_add(delivery), Ordering::Release);
        }
    }

    /// Start a fresh learning epoch after service identity and before ingress.
    pub(crate) fn start(config: Arc<ConfigFile>, engine: &mut Engine) -> Result<Self> {
        Self::start_learning(config, engine, false)
    }

    pub(crate) fn public_research(config: Arc<ConfigFile>, engine: &mut Engine) -> Result<Self> {
        Self::start_learning(config, engine, true)
    }

    fn start_learning(config: Arc<ConfigFile>, engine: &mut Engine, public_only: bool) -> Result<Self> {
        super::resource_pressure::start_observer();
        let before = engine.shared_state();
        let origin = if public_only { Event::BeginPublicStudy } else { Event::BeginWarmup };
        engine.apply(origin.clone())?;
        engine.commit_pending()?;
        let (sequence, hash) = engine.committed_watermark();
        let hash = mm_core::journal::parse_hex(&hash).ok_or("invalid Core head hash")?;
        let policy = config.public_learning.as_ref().ok_or("learning requires the public policy")?;
        let contract = public_learner::identity(policy, &config.binding)?;
        let forming = Instant::now();
        let mut learning = Learning::new(Arc::clone(&config))?;
        learning.observe_step(sequence, hash, &before, &origin, &engine.shared_state())?;
        learning.public.reached((sequence, hash));
        let measured=learning.control.measurement_counts();
        learning.started_at = sequence;
        let state = engine.shared_state();
        let flow = Arc::new(Flow::default());
        flow.head.store(sequence, Ordering::Release);
        flow.head_clock_ns.store(state.clock_ns, Ordering::Release);
        flow.cut.store(sequence, Ordering::Release);
        flow.cut_clock_ns.store(state.clock_ns, Ordering::Release);
        let status = LearningStatus {
            formed: format!("fresh learning at fenced cut {sequence}, execution_source=current_session, post/cancel/amend/residence={measured:?}, ledger position {}", state.ledger.position),
            formation_ns: u64::try_from(forming.elapsed().as_nanos()).unwrap_or(u64::MAX),
            ..LearningStatus::default()
        };
        let (queue, records) = mpsc::channel();
        let (control, controls) = mpsc::channel();
        let (jobs, receiver) = mpsc::channel();
        let status_slot = StatusSlot::default();
        let worker_config = Arc::clone(&config);
        let worker_status = Arc::clone(&status_slot);
        let worker_outcomes = control.clone();
        let worker_flow = Arc::clone(&flow);
        std::thread::Builder::new()
            .name("trader-learning".into())
            .spawn(move || {
                super::placement::leave_event_core();
                let _exit = ThreadExit(Arc::clone(&worker_flow));
                work(public_only, worker_config, receiver, worker_outcomes, worker_flow, worker_status)
            })
            .map_err(|error| format!("learning thread: {error}"))?;
        let driver = Driver {
            public_only,
            config,
            contract,
            learning,
            follower: Follower::at(state, (sequence, hash)),
            generation: 0,
            jobs,
            status_slot,
            solving: false,
            solved: None,
            awaiting: None,
            laws_evaluated: None,
            unreleased_model: None,
            unreleased_model_tried: None,
            renewing: false,
            watched_control: None,
            requests: SolveRequests::default(),
            status_written: None,
            status: status.clone(),
            latest: None,
            flow: Arc::clone(&flow),
        };
        let stopped = Arc::clone(&flow);
        std::thread::Builder::new()
            .name("trader-observe".into())
            .spawn(move || {
                let _exit = ThreadExit(Arc::clone(&stopped));
                let _ = stopped.observer.set(std::thread::current());
                super::placement::leave_event_core();
                driver.run(records, controls);
            })
            .map_err(|error| format!("observation thread: {error}"))?;
        engine.set_observer(commit_observer(queue, Arc::clone(&flow)));
        Ok(Self {
            control, flow, report: Arc::default(), backlog_maximum: (0, 0), alarm: None, background_sample: None,
            calibration_budget_retry: None, status,
        })
    }

    pub(crate) fn status(&self) -> &LearningStatus {
        &self.status
    }

    /// The observation thread has ended: nothing is observed again.
    pub(crate) fn stopped(&self) -> bool {
        self.flow.stopped.load(Ordering::Acquire)
    }

    /// Statistics stopped, were formed again or could not be, since the
    /// last call.
    pub(crate) fn take_alarm(&mut self) -> Option<String> {
        self.alarm.take()
    }

    /// A change in what background work waits for, or in what the fast
    /// path is served by, for the run log; oldest first.
    pub(crate) fn take_background_notes(&mut self) -> impl Iterator<Item = String> + use<> {
        // Detach one finite batch. Producers may refill while we log it.
        let batch = self.flow.notes.try_lock().map(|mut notes| std::mem::take(&mut *notes)).unwrap_or_default();
        batch.into_iter().chain(background::take_notes())
    }

    pub(crate) fn tick(&mut self, engine: &mut Engine) -> Result<Option<Arc<Publication>>> {
        let flow = &self.flow;
        if flow.stopped.load(Ordering::Acquire) {
            return Err("observation thread stopped".into());
        }
        let head = engine.wal_sequence();
        // A report being replaced is read on the next turn.
        let report = match flow.report.try_lock() {
            Ok(report) => Some(Arc::clone(&report)),
            Err(std::sync::TryLockError::Poisoned(report)) => Some(Arc::clone(&report.into_inner())),
            Err(std::sync::TryLockError::WouldBlock) => None,
        };
        if let Some(report) = report.filter(|report| !Arc::ptr_eq(report, &self.report)) {
            let background = self.status.background;
            self.status = report.status.clone();
            self.status.background = background;
            self.report = report;
            self.background_sample = None;
        }
        // The host readings change once per observation; so does this copy,
        // which allocates nothing. The solve requests are the report's.
        let sample = super::resource_pressure::samples();
        if self.background_sample != Some(sample) {
            self.background_sample = Some(sample);
            let requests = self.report.status.background;
            let mut measured = background::status();
            let pending_ns = self.flow.solve_pending_since_ns.load(Ordering::Acquire).checked_sub(1)
                .map(|since| background::elapsed_ns().saturating_sub(since));
            measured.oldest_pending_request_age_ns = measured.oldest_pending_request_age_ns.max(pending_ns);
            measured.solve_requests_merged = requests.solve_requests_merged;
            self.status.background = measured;
        }
        let cut = flow.cut.load(Ordering::Acquire);
        let records = head.saturating_sub(cut);
        let lag_ns = if records == 0 {
            0
        } else {
            flow.head_clock_ns.load(Ordering::Relaxed).saturating_sub(flow.cut_clock_ns.load(Ordering::Relaxed))
        };
        self.backlog_maximum = (self.backlog_maximum.0.max(records), self.backlog_maximum.1.max(lag_ns));
        self.status.cost = LearningCost {
            backlog_records: records,
            backlog_lag_ns: lag_ns,
            backlog_maximum_records: self.backlog_maximum.0,
            backlog_maximum_lag_ns: self.backlog_maximum.1,
            queue_overflows: flow.overflows.load(Ordering::Relaxed),
            queue_capacity: flow.capacity.load(Ordering::Relaxed),
            ..self.report.status.cost
        };
        if let Ok(mut alarm) = flow.alarm.try_lock()
            && alarm.is_some()
        {
            self.alarm = alarm.take();
        }
        self.status.status_errors = flow.status_errors.load(Ordering::Relaxed);
        let bytes_per_index = super::resource_pressure::calibration_index_budget();
        if bytes_per_index != engine.state().calibration_index_budget_bytes()
            && self.calibration_budget_retry.is_none_or(|(refused, retry)| {
                bytes_per_index < refused || Instant::now() >= retry
            })
        {
            match engine.apply(Event::CalibrationIndexBudget { bytes_per_index }) {
                Ok(_) => self.calibration_budget_retry = None,
                Err(reason) => {
                    self.calibration_budget_retry = Some((bytes_per_index, Instant::now() + std::time::Duration::from_secs(1)));
                    self.alarm.get_or_insert_with(|| format!("K8 index budget change refused: {reason}"));
                }
            }
        }
        if self.report.through < flow.last_gap.load(Ordering::Acquire) { return Ok(None); }
        if let Some(refusal) = &self.report.refusal {
            return Err(refusal.clone());
        }
        Ok(self.report.latest.clone())
    }
}

#[cfg(test)]
mod quote_runs;
