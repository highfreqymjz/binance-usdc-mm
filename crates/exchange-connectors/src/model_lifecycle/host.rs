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
    learner::{ControlSolver, LearnerState, Publication},
    public_learner::{self, FitJob, MarketCandidate, PublicState, Recovery, Scored},
    *,
};
use crate::daemon::ConfigFile;
use std::{
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};

const CHECKPOINT: &str = "trader-learning-v1.json.gz";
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
    /// Wall time of the last background solve.
    pub last_solve_ns: Option<u64>,
}

/// The statistics the Trader learns, observed on the event thread.
pub(crate) struct Learning {
    config: Arc<ConfigFile>,
    spec: crate::learning_window::Spec,
    control: LearnerState,
    public: PublicState,
    recovery: Recovery,
    /// Latched: an observation failed. Learning stops; the installed model
    /// and control stay until their own validity ends.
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
        "trader-learning-v1",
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
    Fit(FitJob),
    Solve(Box<SolveJob>),
    Write(PathBuf, Vec<u8>),
}

#[derive(PartialEq)]
struct SolveInputs {
    cut: (u64, [u8; 32]),
    incumbent: Option<(String, CoreWatermark)>,
    refresh: Option<mm_core::control::model::Watermark>,
}

struct SolveJob {
    statistics: LearnerState,
    incumbent: Option<MarketCandidate>,
    official_mark: public_learner::official_mark::Learning,
    memory_continuity_interrupted: bool,
}

enum Outcome {
    Fit(Result<Scored>),
    Solved {
        publication: Result<Option<Arc<Publication>>>,
        refusal: Option<String>,
        elapsed: Duration,
    },
}

fn work(config: Arc<ConfigFile>, jobs: mpsc::Receiver<Job>, outcomes: mpsc::Sender<Outcome>) {
    // Linux nice is per thread: the event and checkpoint threads go first.
    #[cfg(target_os = "linux")]
    super::lower_priority();
    let mut solver = ControlSolver::default();
    let status_path = crate::daemon::state_dir(&config).join(super::learner::STATUS_FILE);
    while let Ok(job) = jobs.recv() {
        let outcome = match job {
            Job::Fit(fit) => {
                let _slot = super::wait_for_background_work();
                Outcome::Fit(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fit.run()))
                    .unwrap_or_else(|_| Err("public market fit panicked".into())))
            }
            Job::Solve(job) => {
                let started = Instant::now();
                let SolveJob { mut statistics, incumbent, official_mark, memory_continuity_interrupted } = *job;
                let publication = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| solver.solve(
                    &config, &mut statistics, incumbent.as_ref(), &official_mark,
                    memory_continuity_interrupted, &status_path,
                ))).unwrap_or_else(|_| {
                    solver = ControlSolver::default();
                    Err("control solve panicked".into())
                });
                Outcome::Solved {
                    publication,
                    refusal: statistics.last_refusal().map(str::to_owned),
                    elapsed: started.elapsed(),
                }
            }
            Job::Write(path, bytes) => {
                // Operator status only: a failed write leaves the older file.
                let _ = super::learner::publish_bytes(&path, &bytes);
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
    pub fit_running: bool,
    pub solve_running: bool,
    pub solves: u64,
    pub solve_failures: u64,
    pub last_solve_error: Option<String>,
    pub cost: LearningCost,
}

/// The learning host the lifecycle drives at the quiet point of each turn.
pub(crate) struct Host {
    config: Arc<ConfigFile>,
    learning: Arc<Mutex<Learning>>,
    jobs: mpsc::Sender<Job>,
    outcomes: mpsc::Receiver<Outcome>,
    solving: bool,
    /// The inputs of the last solve started: the confirmed cut, the public
    /// incumbent law and the pending continuation refresh. The next solve
    /// starts once that one has finished and any of these changed.
    solved_inputs: Option<SolveInputs>,
    status_written: Option<Instant>,
    latest: Option<Arc<Publication>>,
    status: LearningStatus,
}

impl Host {
    /// Form the statistics through the Core head and attach the observer.
    /// Call before any other record is applied in this run.
    pub(crate) fn start(config: Arc<ConfigFile>, engine: &mut Engine) -> Result<Self> {
        super::resource_pressure::start_observer();
        engine.commit_pending()?;
        let (sequence, hash) = engine.committed_watermark();
        let hash = mm_core::journal::parse_hex(&hash).ok_or("invalid Core head hash")?;
        let forming = Instant::now();
        let (learning, formed) = match restore(&config, (sequence, hash)) {
            Ok(restored) => restored,
            // Statistics that cannot be formed from history start at the
            // head; the Trader still recovers, reconciles and protects.
            Err(reason) => {
                let mut learning = Learning::new(Arc::clone(&config))?;
                let state = engine.shared_state();
                learning.control.resume_at(sequence, hash, &state)?;
                let (public, recovery) = PublicState::default().resume_at(
                    (sequence, hash),
                    &public_learner::identity(
                        config.public_learning.as_ref().ok_or("learning requires the public policy")?,
                        &config.binding,
                    )?,
                    &config.binding.contract.identity.instrument,
                    config.public_learning.as_ref().map_or(0, |policy| policy.time_origin_ns),
                    config.binding.contract.units().lot,
                )?;
                learning.public = public;
                learning.recovery = Recovery { checkpoint_loaded: false, ..recovery };
                (learning, format!("{reason}; statistics start at WAL record {sequence}"))
            }
        };
        let learning = Arc::new(Mutex::new(learning));
        engine.set_observer(Some(Box::new(Observer(Arc::clone(&learning)))));
        let (jobs, receiver) = mpsc::channel();
        let (sender, outcomes) = mpsc::channel();
        let worker_config = Arc::clone(&config);
        std::thread::Builder::new()
            .name("trader-learning".into())
            .spawn(move || work(worker_config, receiver, sender))
            .map_err(|error| format!("learning thread: {error}"))?;
        Ok(Self {
            config,
            learning,
            jobs,
            outcomes,
            solving: false,
            solved_inputs: None,
            status_written: None,
            latest: None,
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

    /// The statistics at a Core checkpoint cut, for its checkpoint thread.
    pub(crate) fn checkpoint(&self, cut: (u64, [u8; 32])) -> Result<Option<LearningCheckpoint>> {
        self.lock().checkpoint(cut.0, cut.1)
    }

    /// Collect finished background work, start what is due, and return the
    /// latest release for the lifecycle to install.
    pub(crate) fn tick(&mut self, engine: &mut Engine) -> Result<Option<Arc<Publication>>> {
        let mut decided = false;
        loop {
            match self.outcomes.try_recv() {
                Ok(Outcome::Fit(outcome)) => {
                    let mut learning = self.lock();
                    if let Err(reason) = learning.public.adopt(outcome) {
                        learning.failure.get_or_insert(format!("public warmup adoption: {reason}"));
                    }
                    decided = true;
                }
                Ok(Outcome::Solved { publication, refusal, elapsed }) => {
                    self.solving = false;
                    self.status.solves += 1;
                    self.lock().cost.last_solve_ns = Some(u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX));
                    self.lock().control.note_refusal(refusal);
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
        let mut learning = self.learning.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if learning.failure.is_none() {
            match learning.public.publish_adaptive(policy) {
                Ok(changed) => decided |= changed,
                Err(reason) => {
                    learning.failure.get_or_insert(format!("public adaptive law: {reason}"));
                }
            }
            let contract = public_learner::identity(policy, &self.config.binding)?;
            if let Some(fit) = learning.public.start_fit(policy, &contract, &self.config.binding.contract.identity.instrument) {
                self.jobs.send(Job::Fit(fit)).map_err(|_| "learning thread stopped")?;
                decided = true;
            }
        }
        // The continuation and its release stand at a cut with a confirmed
        // position and granted account health; the event thread waits for one.
        let state = engine.shared_state();
        let confirmed = state.position_confirmed && state.health.is_some();
        // The observer runs on every accepted record: the latest observed
        // record is the engine's chain head, whose state this is.
        let head = engine.chain_head();
        let inputs = learning.control.observed().map(|cut| SolveInputs {
            cut,
            incumbent: learning.public.incumbent().map(|candidate| {
                (candidate.parameters_sha256.clone(), candidate.trained_through.clone())
            }),
            refresh: learning.control.continuation_refresh_through().cloned(),
        });
        if learning.failure.is_none() && !self.solving && confirmed
            && let Some(inputs) = inputs
            && self.solved_inputs.as_ref() != Some(&inputs)
            && head == (inputs.cut.0 + 1, inputs.cut.1)
        {
            let (sequence, hash) = inputs.cut;
            let started = Instant::now();
            let official_mark = learning.public.official_mark()
                .committed_at(CoreWatermark { sequence, chain_hash: mm_core::journal::hex(&hash) })?;
            let job = SolveJob {
                memory_continuity_interrupted: learning.control.take_memory_continuity_interrupted(),
                statistics: learning.control.snapshot_at(state)?,
                incumbent: learning.public.incumbent().cloned(),
                official_mark,
            };
            learning.note_snapshot(started);
            self.jobs.send(Job::Solve(Box::new(job))).map_err(|_| "learning thread stopped")?;
            self.solving = true;
            self.solved_inputs = Some(inputs);
        }
        if self.status_written.is_none_or(|at| at.elapsed() >= public_learner::STATUS_INTERVAL) {
            self.status_written = Some(Instant::now());
            let contract = public_learner::identity(policy, &self.config.binding)?;
            if let Ok(bytes) = learning.public.status(&contract, &learning.recovery) {
                let path = crate::daemon::state_dir(&self.config).join(public_learner::STATUS);
                let _ = self.jobs.send(Job::Write(path, bytes));
            }
        }
        self.status.failure = learning.failure.clone();
        self.status.fit_running = learning.public.fit_running();
        self.status.solve_running = self.solving;
        self.status.cost = learning.cost;
        drop(learning);
        if decided {
            // A fitted law or a started fit is state the next restart must
            // not lose or repeat from an earlier window.
            engine.request_checkpoint();
        }
        Ok(self.latest.clone())
    }
}
