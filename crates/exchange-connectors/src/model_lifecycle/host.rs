//! Learning inside the Trader (final design §1–§2).
//!
//! - The event thread observes every record the Core accepts, once and in
//!   WAL order, through `Engine::set_observer`: the same (before, event,
//!   after) triple the retired Learner replayed from the WAL. Statistics
//!   change incrementally there; nothing heavy runs on that thread.
//! - One background thread runs the public warmup fit and the control solve
//!   (market law, continuation, inventory reference) over immutable
//!   snapshots: the Core state `Arc` and a copy of the statistics.
//! - Its releases return over a channel; the lifecycle installs them on the
//!   event thread through the ordinary Core events, so persistence before
//!   send and replay determinism are those of every other Core event.
//! - The statistics are written beside each Core checkpoint, at its cut.
//!   A restart replays the retained records after that cut through the same
//!   observer; without a usable statistics checkpoint it rebuilds once from
//!   the retained WAL.
use super::{
    background::{self, BackgroundStatus, Kind, Need, Shortage},
    learner::{Awaits, ControlSolver, LearnerState, Publication},
    public_learner::{self, CatchUp, FitJob, MarketCandidate, PublicState, Recovery, Scored},
    *,
};
use crate::daemon::ConfigFile;
use std::{
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};

const CHECKPOINT: &str = "trader-learning-v2.json.gz";
const CHECKPOINT_PREFIX: &str = "trader-learning-v";

/// What the event thread spends on learning.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct LearningCost {
    pub observed_records: u64,
    pub observe_total_ns: u64,
    pub observe_maximum_ns: u64,
    /// Copying the statistics for the last solve or checkpoint.
    pub last_snapshot_ns: Option<u64>,
    pub maximum_snapshot_ns: u64,
    #[serde(default)]
    pub snapshots: u64,
    #[serde(default)]
    pub snapshot_total_ns: u64,
    /// Encoding the public learner's operator status on the event thread.
    #[serde(default)]
    pub status_encodings: u64,
    #[serde(default)]
    pub status_encode_total_ns: u64,
    #[serde(default)]
    pub status_encode_maximum_ns: u64,
    /// Wall time of the last background solve.
    pub last_solve_ns: Option<u64>,
    /// CPU time the learning thread received for it.
    #[serde(default)]
    pub last_solve_cpu_ns: Option<u64>,
}

/// The statistics the Trader learns, observed on the event thread.
pub(crate) struct Learning {
    config: Arc<ConfigFile>,
    spec: crate::learning_window::Spec,
    control: LearnerState,
    public: PublicState,
    recovery: Recovery,
    /// An observation failed: nothing more is observed, snapshotted or
    /// checkpointed until the host restarts the statistics at the Core head.
    /// The installed model and control stay until their own validity ends.
    failure: Option<String>,
    cost: LearningCost,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    sequence: u64,
    chain_hash: String,
    control: LearnerState,
    public: PublicState,
}

/// The statistics at a Core checkpoint cut, for the checkpoint thread.
pub(crate) struct LearningCheckpoint {
    directory: PathBuf,
    identity: String,
    saved: Saved,
}

impl LearningCheckpoint {
    /// Written after the Core checkpoint of the same cut.
    pub(crate) fn write(self) -> Result<()> {
        super::evidence_checkpoint::publish_state(&self.directory, CHECKPOINT, &self.identity, &self.saved)?;
        super::evidence_checkpoint::remove_stale_artifacts(&self.directory, CHECKPOINT_PREFIX, ".json.gz", CHECKPOINT)
    }
}

fn identity(config: &ConfigFile) -> Result<String> {
    let policy = config.model_lifecycle.as_ref().ok_or("learning requires the model lifecycle")?;
    let public = config.public_learning.as_ref().ok_or("learning requires the public policy")?;
    mm_core::joint::controller::fingerprint(&(
        "trader-learning-v2",
        super::learner::identity(policy, &config.binding)?,
        public_learner::identity(public, &config.binding)?,
    ))
}

impl Learning {
    fn new(config: Arc<ConfigFile>) -> Result<Self> {
        let spec = config.public_learning.as_ref().ok_or("learning requires the public policy")?.spec()?;
        Ok(Self {
            config,
            spec,
            control: LearnerState::default(),
            public: PublicState::default(),
            recovery: Recovery {
                checkpoint_loaded: false,
                wal_sequence: None,
                window_records: 0,
                incumbent_parameters_sha256: None,
            },
            failure: None,
            cost: LearningCost::default(),
        })
    }

    fn observe_record(
        &mut self, sequence: u64, hash: [u8; 32], before: &Arc<State>, event: &Event, after: &Arc<State>,
    ) -> Result<()> {
        let policy = self.config.public_learning.as_ref().ok_or("learning requires the public policy")?;
        self.control.observe(&self.config, sequence, hash, before, event, after)?;
        self.public.observe(policy, &self.spec, sequence, hash, before, event, after)
    }

    fn observe(&mut self, sequence: u64, hash: [u8; 32], before: &Arc<State>, event: &Event, after: &Arc<State>) {
        if self.failure.is_some() {
            return;
        }
        let started = Instant::now();
        if let Err(reason) = self.observe_record(sequence, hash, before, event, after) {
            self.failure = Some(format!("learning stopped at WAL record {sequence}: {reason}"));
        }
        let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let cost = &mut self.cost;
        cost.observed_records = cost.observed_records.saturating_add(1);
        cost.observe_total_ns = cost.observe_total_ns.saturating_add(elapsed);
        cost.observe_maximum_ns = cost.observe_maximum_ns.max(elapsed);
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

    /// The statistics at the Core checkpoint cut `(sequence, hash)`: every
    /// record through it has been observed (the observer runs on commit).
    fn checkpoint(&mut self, sequence: u64, hash: [u8; 32]) -> Result<Option<LearningCheckpoint>> {
        if self.failure.is_some() {
            return Ok(None);
        }
        if self.control.observed() != Some((sequence, hash)) || self.public.position() != Some(&(sequence, hash)) {
            return Err("learning statistics are not at the Core checkpoint cut".into());
        }
        let started = Instant::now();
        let chain_hash = mm_core::journal::hex(&hash);
        let saved = Saved {
            sequence,
            chain_hash: chain_hash.clone(),
            control: self.control.clone(),
            public: self.public.committed_at(CoreWatermark { sequence, chain_hash })?,
        };
        self.note_snapshot(started);
        Ok(Some(LearningCheckpoint {
            directory: crate::daemon::state_dir(&self.config),
            identity: identity(&self.config)?,
            saved,
        }))
    }
}

struct Observer(Arc<Mutex<Learning>>);

impl mm_core::engine::CommitObserver for Observer {
    fn observe(&mut self, sequence: u64, chain_hash: [u8; 32], before: &Arc<State>, event: &Event, after: &Arc<State>) {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .observe(sequence, chain_hash, before, event, after);
    }
}

static DECODED_EVENTS: std::sync::LazyLock<mm_core::engine::DecodedWalEvents> =
    std::sync::LazyLock::new(mm_core::engine::DecodedWalEvents::default);

/// Rebuild the statistics through the Core's committed head: from the
/// statistics checkpoint and the records after it, or else once from the
/// retained WAL. Returns the statistics and a note on how they were formed.
fn restore(config: &Arc<ConfigFile>, head: (u64, [u8; 32])) -> Result<(Learning, String)> {
    let directory = crate::daemon::state_dir(config);
    let identity = identity(config)?;
    let policy = config.public_learning.as_ref().ok_or("learning requires the public policy")?;
    let contract = public_learner::identity(policy, &config.binding)?;
    let instrument = config.binding.contract.identity.instrument.clone();
    let lot = config.binding.contract.units().lot;
    let saved = super::evidence_checkpoint::read_state::<Saved>(&directory, CHECKPOINT, &identity, CHECKPOINT_PREFIX);
    let warm = match saved {
        Ok(Some(saved)) if saved.sequence <= head.0 => {
            let hash = mm_core::journal::parse_hex(&saved.chain_hash).ok_or("invalid learning checkpoint hash")?;
            let learning = std::cell::RefCell::new(Learning::new(Arc::clone(config))?);
            let Saved { sequence, control, public, .. } = saved;
            let mut control = Some(control);
            let mut public = Some(public);
            let mut recovery = None;
            let replayed = Engine::inspect_history_after_checkpoint(
                &config.core_wal, config.maximum_record_bytes, (sequence, hash), head.0, &DECODED_EVENTS,
                |state| {
                    let mut restored = control.take().ok_or("learning statistics already restored")?;
                    restored.resume_at(sequence, hash, state)?;
                    learning.borrow_mut().control = restored;
                    let (restored, formed) = public.take().ok_or("learning statistics already restored")?
                        .resume_at((sequence, hash), &contract, &instrument, policy.time_origin_ns, lot)?;
                    learning.borrow_mut().public = restored;
                    recovery = Some(formed);
                    Ok(())
                },
                |sequence, hash, _, before, event, after| {
                    learning.borrow_mut().observe_record(sequence, hash, before, event, after)
                },
            );
            let mut learning = learning.into_inner();
            match replayed {
                Ok((_, actual)) if actual == head.1 => {
                    if let Some(recovery) = recovery {
                        learning.recovery = recovery;
                    }
                    Ok((learning, format!("statistics restored at WAL record {sequence} and replayed through {}", head.0)))
                }
                Ok(_) => Err("learning replay ended on another Core chain".to_string()),
                Err(reason) => Err(reason),
            }
        }
        Ok(Some(saved)) => Err(format!("learning checkpoint at {} is ahead of the Core head {}", saved.sequence, head.0)),
        Ok(None) => Err("no learning checkpoint".into()),
        Err(reason) => Err(reason),
    };
    let warm_refusal = match warm {
        Ok(restored) => return Ok(restored),
        Err(reason) => reason,
    };
    let mut learning = Learning::new(Arc::clone(config))?;
    let mut position = None;
    let rebuilt = Engine::inspect_history_through_bookmarks(
        &config.core_wal, config.maximum_record_bytes, head.0, Some(head.1), &mut position, Some(&DECODED_EVENTS),
        |_| true,
        |sequence, hash, _, before, event, after| learning.observe_record(sequence, hash, before, event, after),
    );
    match rebuilt {
        Ok(_) => {
            learning.recovery.wal_sequence = Some(head.0);
            Ok((learning, format!("{warm_refusal}; statistics rebuilt from the retained WAL through {}", head.0)))
        }
        Err(reason) => Err(format!("{warm_refusal}; WAL rebuild: {reason}")),
    }
}

enum Job {
    /// A warmup fit of learning generation `.0`.
    Fit(u64, FitJob),
    /// The fitted trainer of generation `.0` replays the operations deferred
    /// during its fit, off the event thread.
    CatchUp(u64, CatchUp),
    Solve(Box<SolveJob>),
    /// The status slot holds a newer operator status to write.
    Status,
}

#[derive(PartialEq)]
struct SolveInputs {
    cut: (u64, [u8; 32]),
    incumbent: Option<(String, CoreWatermark)>,
    refresh: Option<mm_core::control::model::Watermark>,
}

/// The inputs a solve's refusal can wait for (`Awaits`): none of them moves
/// with the cut alone. A solve that waits is restarted when one changes.
#[derive(PartialEq)]
struct Dependencies {
    confirmed: bool,
    incumbent: Option<(String, CoreWatermark)>,
    refresh: Option<mm_core::control::model::Watermark>,
    official_mark_law: Option<String>,
    model_available: bool,
    /// The installed control, whether it still applies, and whether its
    /// review period has passed so that its renewal is due.
    control: Option<(String, bool, bool)>,
}

impl Dependencies {
    fn at(state: &State, learning: &Learning) -> Result<Self> {
        let now_ns = state.clock_ns;
        let control = state.control.as_deref().map(|control| -> Result<(String, bool, bool)> {
            // Applicability includes the priced domain: current facts that
            // leave it (Funding window or rate, funded inventory lattice)
            // change this dependency and restart a waiting solve.
            Ok((control.sha256()?, state.applicable_installed_control(now_ns).is_ok(), control.renewal_due(now_ns)))
        }).transpose()?;
        Ok(Self {
            confirmed: state.position_confirmed && state.health.is_some(),
            incumbent: learning.public.incumbent().map(|candidate| {
                (candidate.parameters_sha256.clone(), candidate.trained_through.clone())
            }),
            refresh: learning.control.continuation_refresh_through().cloned(),
            official_mark_law: learning.public.official_mark().frozen_sha256().map(str::to_owned),
            model_available: state.model_fault.is_none() && state.model_unavailable.is_none(),
            control,
        })
    }
}

struct SolveJob {
    statistics: LearnerState,
    incumbent: Option<MarketCandidate>,
    official_mark: public_learner::official_mark::Learning,
    memory_continuity_interrupted: bool,
}

enum Outcome {
    Fit(u64, Result<Scored>),
    CaughtUp(u64, Result<(Scored, mm_core::joint::hawkes::Parameters)>),
    Solved {
        publication: Result<Option<Arc<Publication>>>,
        refusal: Option<String>,
        awaits: Option<Awaits>,
        elapsed: Duration,
        /// CPU time of the pass on the learning thread.
        cpu_ns: Option<u64>,
        /// Whether the pass ran policy improvement of the reference.
        improved_reference: bool,
    },
}

/// The latest operator status, written by the learning thread. Only the
/// newest is kept: a long solve never queues older ones behind it.
type StatusSlot = Arc<Mutex<Option<(PathBuf, Vec<u8>)>>>;

fn work(config: Arc<ConfigFile>, jobs: mpsc::Receiver<Job>, outcomes: mpsc::Sender<Outcome>, status: StatusSlot) {
    // Every other thread of the Trader goes first (idle scheduling class).
    background::enter_learning_thread();
    let mut solver = ControlSolver::default();
    let status_path = crate::daemon::state_dir(&config).join(super::learner::STATUS_FILE);
    while let Ok(job) = jobs.recv() {
        let outcome = match job {
            Job::Fit(generation, fit) => {
                let _slot = background::wait_for_slot(Kind::PublicFit, true);
                let _unit = background::Unit::begin(Kind::PublicFit);
                Outcome::Fit(generation, std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fit.run()))
                    .unwrap_or_else(|_| Err("public market fit panicked".into())))
            }
            Job::CatchUp(generation, job) => {
                // Real observations deferred for the fitted law: their
                // replay waits for memory only, never for the foreground.
                let _slot = background::wait_for_slot(Kind::PublicCatchUp, false);
                let _unit = background::Unit::begin(Kind::PublicCatchUp);
                Outcome::CaughtUp(generation, std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.run()))
                    .unwrap_or_else(|_| Err("public warmup catch-up panicked".into())))
            }
            Job::Solve(job) => {
                let unit = background::Unit::begin(Kind::ControlSolve);
                let improvements = background::units(Kind::FullReference);
                let SolveJob { mut statistics, incumbent, official_mark, memory_continuity_interrupted } = *job;
                let publication = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| solver.solve(
                    &config, &mut statistics, incumbent.as_ref(), &official_mark,
                    memory_continuity_interrupted, &status_path,
                ))).unwrap_or_else(|_| {
                    solver = ControlSolver::default();
                    Err("control solve panicked".into())
                });
                let measured = unit.end();
                Outcome::Solved {
                    awaits: publication.as_ref().ok().and(solver.awaits()),
                    publication,
                    refusal: statistics.last_refusal().map(str::to_owned),
                    elapsed: measured.wall,
                    cpu_ns: measured.cpu_ns,
                    improved_reference: background::units(Kind::FullReference) != improvements,
                }
            }
            Job::Status => {
                let latest = status.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
                // Operator status only: a failed write leaves the older file.
                if let Some((path, bytes)) = latest {
                    let _unit = background::Unit::begin(Kind::Status);
                    let _ = super::learner::publish_bytes(&path, &bytes);
                }
                continue;
            }
        };
        if outcomes.send(outcome).is_err() {
            return;
        }
    }
}

/// What the lifecycle reports about learning.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LearningStatus {
    pub formed: String,
    /// Wall time spent forming the statistics at start (checkpoint replay
    /// or WAL rebuild).
    pub formation_ns: u64,
    pub failure: Option<String>,
    /// Observation failures after which the statistics restarted at the
    /// Core head, and the last such failure.
    #[serde(default)]
    pub resynchronizations: u64,
    #[serde(default)]
    pub last_resynchronized_failure: Option<String>,
    pub fit_running: bool,
    pub solve_running: bool,
    pub solves: u64,
    pub solve_failures: u64,
    pub last_solve_error: Option<String>,
    /// What the last solve's refusal waits for, if no later cut alone can
    /// change it (`MarketLaw`, `OfficialMarkLaw`).
    #[serde(default)]
    pub solve_awaits: Option<String>,
    pub cost: LearningCost,
    /// Host capacity, background CPU, deferrals and their causes.
    #[serde(default)]
    pub background: BackgroundStatus,
}

/// The control solve requests the host has not started, and what the next
/// one is admitted against. A request is the newest confirmed cut: a newer
/// cut replaces an unstarted one (the statistics behind it are observed
/// either way), so at most one is ever pending.
#[derive(Default)]
struct SolveRequests {
    /// CPU time of the last pass that ran no policy improvement: what the
    /// smallest useful pass needs (model, continuation, and the published
    /// reference evaluated or transported).
    pass_cpu_ns: Option<u64>,
    /// The need and validity the last admitted solve was judged on.
    admitted_on: Option<Need>,
    /// Sequence of the pending request's cut and when the oldest request
    /// it replaced became due.
    pending: Option<(u64, Instant)>,
    merged: u64,
    /// The causes of the current deferral episode, in order of appearance.
    deferred_by: Vec<Shortage>,
    /// A change for the run log, taken by the lifecycle.
    note: Option<String>,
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
            None => self.pending = Some((sequence, Instant::now())),
        }
    }

    fn defer(&mut self, sequence: u64, cause: Shortage, need: Option<Need>) {
        self.pend(sequence);
        background::note_deferred(Kind::ControlSolve, cause);
        if !self.deferred_by.contains(&cause) {
            if self.deferred_by.is_empty() {
                let need = need.map_or_else(String::new, |need| format!(
                    "; needs {} ms of CPU inside {} ms of validity", need.cpu_ns / 1_000_000, need.validity_ns / 1_000_000,
                ));
                self.note = Some(format!(
                    "background control solve deferred: {} ({}{need}); the published reference serves until its own validity ends",
                    cause.name(), background::describe(),
                ));
            }
            self.deferred_by.push(cause);
        }
    }

    fn start(&mut self, need: Option<Need>) {
        background::note_admitted(Kind::ControlSolve);
        let waited = self.pending.take().map(|(_, since)| since.elapsed());
        if !self.deferred_by.is_empty() {
            let causes = std::mem::take(&mut self.deferred_by).into_iter().map(Shortage::name).collect::<Vec<_>>();
            self.note = Some(format!(
                "background control solve started after {} ms deferred by {}",
                waited.map_or(0, |waited| waited.as_millis()), causes.join(", "),
            ));
        }
        self.admitted_on = need;
    }
}

/// The learning host the lifecycle drives at the quiet point of each turn.
pub(crate) struct Host {
    config: Arc<ConfigFile>,
    /// The public learner identity of this configuration.
    contract: String,
    learning: Arc<Mutex<Learning>>,
    /// Incremented when the statistics restart at the Core head; a fit
    /// started on earlier statistics is dropped.
    generation: u64,
    jobs: mpsc::Sender<Job>,
    outcomes: mpsc::Receiver<Outcome>,
    status_slot: StatusSlot,
    solving: bool,
    /// The inputs of the last solve started: the confirmed cut, the public
    /// incumbent law and the pending continuation refresh. The next solve
    /// starts once that one has finished and any of these changed.
    solved_inputs: Option<SolveInputs>,
    /// The dependencies at the start of the running or last solve.
    solve_dependencies: Option<Dependencies>,
    /// What the last solve waits for, and its dependencies at its start:
    /// while it holds, the next solve starts only when they change.
    awaiting: Option<(Awaits, Dependencies)>,
    status_written: Option<Instant>,
    latest: Option<Arc<Publication>>,
    requests: SolveRequests,
    /// The host observation `status.background` was built at.
    background_sample: Option<u64>,
    status: LearningStatus,
}

/// Statistics that start at the Core cut `(sequence, hash)`, whose state is
/// `state`: no record before it is observed.
fn start_at(config: &Arc<ConfigFile>, (sequence, hash): (u64, [u8; 32]), state: &Arc<State>) -> Result<Learning> {
    let policy = config.public_learning.as_ref().ok_or("learning requires the public policy")?;
    let mut learning = Learning::new(Arc::clone(config))?;
    learning.control.resume_at(sequence, hash, state)?;
    let (public, recovery) = PublicState::default().resume_at(
        (sequence, hash),
        &public_learner::identity(policy, &config.binding)?,
        &config.binding.contract.identity.instrument,
        policy.time_origin_ns,
        config.binding.contract.units().lot,
    )?;
    learning.public = public;
    learning.recovery = Recovery { checkpoint_loaded: false, ..recovery };
    Ok(learning)
}

impl Host {
    /// Form the statistics through the Core head and attach the observer.
    /// Call before any other record is applied in this run.
    pub(crate) fn start(config: Arc<ConfigFile>, engine: &mut Engine) -> Result<Self> {
        super::resource_pressure::start_observer();
        engine.commit_pending()?;
        let (sequence, hash) = engine.committed_watermark();
        let hash = mm_core::journal::parse_hex(&hash).ok_or("invalid Core head hash")?;
        let contract = public_learner::identity(
            config.public_learning.as_ref().ok_or("learning requires the public policy")?, &config.binding,
        )?;
        let forming = Instant::now();
        let (learning, formed) = match restore(&config, (sequence, hash)) {
            Ok(restored) => restored,
            // Statistics that cannot be formed from history start at the
            // head; the Trader still recovers, reconciles and protects.
            Err(reason) => (
                start_at(&config, (sequence, hash), &engine.shared_state())?,
                format!("{reason}; statistics start at WAL record {sequence}"),
            ),
        };
        let learning = Arc::new(Mutex::new(learning));
        engine.set_observer(Some(Box::new(Observer(Arc::clone(&learning)))));
        let (jobs, receiver) = mpsc::channel();
        let (sender, outcomes) = mpsc::channel();
        let status_slot = StatusSlot::default();
        let worker_config = Arc::clone(&config);
        let worker_status = Arc::clone(&status_slot);
        std::thread::Builder::new()
            .name("trader-learning".into())
            .spawn(move || work(worker_config, receiver, sender, worker_status))
            .map_err(|error| format!("learning thread: {error}"))?;
        Ok(Self {
            config,
            contract,
            learning,
            generation: 0,
            jobs,
            outcomes,
            status_slot,
            solving: false,
            solved_inputs: None,
            solve_dependencies: None,
            awaiting: None,
            status_written: None,
            latest: None,
            requests: SolveRequests::default(),
            background_sample: None,
            status: LearningStatus {
                formed,
                formation_ns: u64::try_from(forming.elapsed().as_nanos()).unwrap_or(u64::MAX),
                ..LearningStatus::default()
            },
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Learning> {
        self.learning.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn status(&self) -> &LearningStatus {
        &self.status
    }

    /// A deferral of the control solve that began or ended, for the run log.
    pub(crate) fn take_background_note(&mut self) -> Option<String> {
        self.requests.note.take()
    }

    /// The statistics at a Core checkpoint cut, for its checkpoint thread.
    pub(crate) fn checkpoint(&self, cut: (u64, [u8; 32])) -> Result<Option<LearningCheckpoint>> {
        self.lock().checkpoint(cut.0, cut.1)
    }

    /// Whether the waiting refusal still describes what the next solve
    /// could change: the model release it made is installed (or restates
    /// the installed economic law), so only its dependencies remain.
    fn awaiting_holds(&self, awaits: Awaits, state: &State) -> bool {
        match awaits {
            Awaits::MarketLaw => true,
            Awaits::OfficialMarkLaw => {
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

    /// Collect finished background work, start what is due, and return the
    /// latest release for the lifecycle to install.
    pub(crate) fn tick(&mut self, engine: &mut Engine) -> Result<Option<Arc<Publication>>> {
        let tick_started = Instant::now();
        let mut decided = false;
        loop {
            match self.outcomes.try_recv() {
                Ok(Outcome::Fit(generation, outcome)) => {
                    // A fit of statistics since restarted has no adoption state.
                    if generation != self.generation {
                        continue;
                    }
                    // A fitted law is caught up on the learning thread first:
                    // replaying every record observed during the fit here
                    // held the event thread for the length of the fit's backlog.
                    let mut learning = self.lock();
                    match learning.public.catch_up(outcome) {
                        Ok(Some(job)) => {
                            self.jobs.send(Job::CatchUp(self.generation, job)).map_err(|_| "learning thread stopped")?;
                        }
                        Ok(None) => decided = true,
                        Err(reason) => {
                            learning.failure.get_or_insert(format!("public warmup adoption: {reason}"));
                            decided = true;
                        }
                    }
                }
                Ok(Outcome::CaughtUp(generation, caught_up)) => {
                    if generation != self.generation {
                        continue;
                    }
                    let mut learning = self.lock();
                    if let Err(reason) = learning.public.adopt(caught_up) {
                        learning.failure.get_or_insert(format!("public warmup adoption: {reason}"));
                    }
                    decided = true;
                }
                Ok(Outcome::Solved { publication, refusal, awaits, elapsed, cpu_ns, improved_reference }) => {
                    self.solving = false;
                    self.status.solves += 1;
                    self.status.solve_awaits = awaits.map(|awaits| format!("{awaits:?}"));
                    self.awaiting = awaits.zip(self.solve_dependencies.take());
                    if !improved_reference && cpu_ns.is_some() {
                        self.requests.pass_cpu_ns = cpu_ns;
                    }
                    if refusal.as_deref().is_some_and(|reason| reason.contains("publication deadline")) {
                        background::note_deadline_stop();
                    }
                    {
                        let mut learning = self.lock();
                        learning.cost.last_solve_ns = Some(u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX));
                        learning.cost.last_solve_cpu_ns = cpu_ns;
                        learning.control.note_refusal(refusal);
                    }
                    match publication {
                        Ok(Some(publication)) => {
                            self.latest = Some(publication);
                            self.status.last_solve_error = None;
                        }
                        Ok(None) => self.status.last_solve_error = None,
                        Err(reason) => {
                            self.status.solve_failures += 1;
                            self.status.last_solve_error = Some(reason);
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err("learning thread stopped".into());
                }
            }
        }
        let policy = self.config.public_learning.as_ref().ok_or("learning requires the public policy")?;
        let state = engine.shared_state();
        // The observer runs on every accepted record: the latest observed
        // record is the engine's chain head, whose state this is.
        let head = engine.chain_head();
        let mut learning = self.learning.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(reason) = learning.failure.clone()
            && let Some(sequence) = head.0.checked_sub(1)
        {
            // An observation failed: the statistics since their last complete
            // cut are not a learning cut, and none of them is published or
            // checkpointed. They restart at the current head, an explicit
            // coverage boundary, as at a start without usable history. The
            // installed model, control and protection stay as they are.
            match start_at(&self.config, (sequence, head.1), &state) {
                Ok(mut fresh) => {
                    fresh.cost = learning.cost;
                    *learning = fresh;
                    self.generation += 1;
                    self.solved_inputs = None;
                    self.awaiting = None;
                    self.status.resynchronizations += 1;
                    self.status.formed = format!("{reason}; statistics restarted at WAL record {sequence}");
                    self.status.last_resynchronized_failure = Some(reason);
                    decided = true;
                }
                Err(refused) => {
                    learning.failure = Some(format!("{reason}; restart at WAL record {sequence} refused: {refused}"));
                }
            }
        }
        if tick_started.elapsed().as_millis() >= 200 { eprintln!("learning outcomes/resync took {} ms", tick_started.elapsed().as_millis()); }
        let phase_started = Instant::now();
        if learning.failure.is_none() {
            match learning.public.publish_adaptive(policy) {
                Ok(changed) => decided |= changed,
                Err(reason) => {
                    learning.failure.get_or_insert(format!("public adaptive law: {reason}"));
                }
            }
            if let Some(fit) = learning.public.start_fit(policy, &self.contract, &self.config.binding.contract.identity.instrument) {
                self.jobs.send(Job::Fit(self.generation, fit)).map_err(|_| "learning thread stopped")?;
                decided = true;
            }
        }
        if phase_started.elapsed().as_millis() >= 200 { eprintln!("learning publish/fit took {} ms", phase_started.elapsed().as_millis()); }
        let phase_started = Instant::now();
        // The continuation and its release stand at a cut with a confirmed
        // position and granted account health; the event thread waits for one.
        let confirmed = state.position_confirmed && state.health.is_some();
        if self.solving && learning.failure.is_none() && confirmed
            && let Some(cut) = learning.control.observed()
            && self.solved_inputs.as_ref().is_some_and(|inputs| inputs.cut != cut)
        {
            // A newer cut while a solve runs: one request, replaced by each
            // newer cut, waits for the running solve to return.
            self.requests.pend(cut.0);
        }
        if learning.failure.is_none() && !self.solving && confirmed
            && let Some(cut) = learning.control.observed()
            && head == (cut.0 + 1, cut.1)
        {
            let dependencies = Dependencies::at(&state, &learning)?;
            let due = match &self.awaiting {
                Some((awaits, waited)) if self.awaiting_holds(*awaits, &state) => waited != &dependencies,
                _ => self.solved_inputs.as_ref().is_none_or(|inputs| {
                    inputs.cut != cut || inputs.incumbent != dependencies.incumbent || inputs.refresh != dependencies.refresh
                }),
            };
            // A pass renews or replaces a reference that still applies only
            // if it can return inside the validity its result would carry:
            // the CPU the last pass without policy improvement took, at the
            // rate the host delivers now, against the validity window of the
            // installed control (the window the solver publishes with). With
            // no applicable reference there is nothing to keep using, and
            // the pass is judged on the host's shortages alone.
            let need = if due {
                state.applicable_installed_control(state.clock_ns).ok()
                    .zip(self.requests.pass_cpu_ns)
                    .map(|(control, cpu_ns)| Need {
                        cpu_ns,
                        validity_ns: control.valid_until_ns.saturating_sub(control.published_at_ns),
                    })
            } else {
                None
            };
            let shortage = if due { background::shortage(need) } else { None };
            if let Some(cause) = shortage {
                // Nothing is copied or queued: the statistics keep observing
                // and the next turn judges the then newest cut.
                self.requests.defer(cut.0, cause, need);
            } else if due {
                self.requests.start(need);
                let (sequence, hash) = cut;
                let started = Instant::now();
                let official_mark = learning.public.official_mark()
                    .committed_at(CoreWatermark { sequence, chain_hash: mm_core::journal::hex(&hash) })?;
                let job = SolveJob {
                    memory_continuity_interrupted: learning.control.take_memory_continuity_interrupted(),
                    statistics: learning.control.snapshot_at(Arc::clone(&state))?,
                    incumbent: learning.public.incumbent().cloned(),
                    official_mark,
                };
                learning.note_snapshot(started);
                self.jobs.send(Job::Solve(Box::new(job))).map_err(|_| "learning thread stopped")?;
                self.solving = true;
                self.solved_inputs = Some(SolveInputs {
                    cut,
                    incumbent: dependencies.incumbent.clone(),
                    refresh: dependencies.refresh.clone(),
                });
                self.solve_dependencies = Some(dependencies);
                self.awaiting = None;
            }
        }
        if phase_started.elapsed().as_millis() >= 200 { eprintln!("learning solve start took {} ms", phase_started.elapsed().as_millis()); }
        let phase_started = Instant::now();
        if self.status_written.is_none_or(|at| at.elapsed() >= public_learner::STATUS_INTERVAL) {
            self.status_written = Some(Instant::now());
            let started = Instant::now();
            let encoded = learning.public.status(&self.contract, &learning.recovery);
            learning.note_status_encoding(started);
            if let Ok(bytes) = encoded {
                let path = crate::daemon::state_dir(&self.config).join(public_learner::STATUS);
                let previous = self.status_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                    .replace((path, bytes));
                // One wake-up per pending status: a slot already full has one queued.
                if previous.is_none() {
                    let _ = self.jobs.send(Job::Status);
                }
            }
        }
        if phase_started.elapsed().as_millis() >= 200 { eprintln!("learning status took {} ms", phase_started.elapsed().as_millis()); }
        self.status.failure = learning.failure.clone();
        self.status.fit_running = learning.public.fit_running();
        self.status.solve_running = self.solving;
        self.status.cost = learning.cost;
        drop(learning);
        // The host readings change once per observation; so does this copy.
        let sample = super::resource_pressure::samples();
        if self.background_sample != Some(sample) {
            self.background_sample = Some(sample);
            let mut reported = background::status();
            let pending_ns = self.requests.pending.as_ref()
                .map(|(_, since)| u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX));
            reported.oldest_pending_request_age_ns = reported.oldest_pending_request_age_ns.max(pending_ns);
            reported.solve_requests_merged = self.requests.merged;
            reported.solve_need_cpu_ns = self.requests.admitted_on.map(|need| need.cpu_ns);
            reported.solve_validity_ns = self.requests.admitted_on.map(|need| need.validity_ns);
            self.status.background = reported;
        }
        if decided {
            // A fitted law, a started fit or restarted statistics are state
            // the next restart must not lose or repeat from an earlier window.
            engine.request_checkpoint();
        }
        Ok(self.latest.clone())
    }
}
