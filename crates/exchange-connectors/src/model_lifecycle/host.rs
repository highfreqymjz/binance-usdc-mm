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
//!   observer. When the ledger no longer holds those records (a watchdog
//!   takeover handed back: the promoted ledger starts after the takeover's
//!   own checkpoints), the saved statistics continue at the oldest later
//!   Core checkpoint and the span between is reported as unobserved.
//!   Only without a usable statistics checkpoint are they rebuilt from the
//!   retained WAL, or started empty at the head.
use super::{
    learner::{Awaits, CommandReconciliation, ControlSolver, LearnerState, Publication},
    public_learner::{self, CatchUp, FitJob, MarketCandidate, PublicState, Recovery, Scored},
    *,
};
use crate::daemon::ConfigFile;
use std::{
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};

const CHECKPOINT: &str = "trader-learning-v3.json.gz";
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
        "trader-learning-v3",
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

    /// The records after the statistics' cut up to the Core cut `cut`, whose
    /// state is `state`, were not observed: both statistics close what was
    /// open the way a restart closes it and stand at `cut`.
    fn resume_after_gap(&mut self, saved: (u64, [u8; 32]), cut: (u64, [u8; 32]), state: &Arc<State>) -> Result<()> {
        let policy = self.config.public_learning.as_ref().ok_or("learning requires the public policy")?;
        self.control.resume_after_gap(&self.config, saved, cut, state)?;
        self.public.observe(policy, &self.spec, cut.0, cut.1, state, &Event::Restart, state)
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

/// Records the statistics did not observe.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Unobserved {
    /// The learning checkpoint cut the statistics continue from.
    pub after: u64,
    /// The Core cut they continue at: records `after + 1 ..= through` are
    /// not in them.
    pub through: u64,
    /// The ledger's chain confirmed the saved cut by its hash (the retained
    /// WAL holds the record after that cut, or the writer retains the cut). False:
    /// the records that would link it are gone, and the checkpoint was
    /// accepted by its deployment identity and its agreement with the cuts
    /// and counts the Core state carries as verified.
    pub saved_cut_authenticated: bool,
    pub reason: String,
}

/// How statistics were formed, for the operator status.
struct Formed {
    note: String,
    continued_from: Option<u64>,
    unobserved: Option<Unobserved>,
    history_lost: Option<String>,
}

impl Formed {
    /// No learning checkpoint was continued.
    fn lost(note: String, reason: String) -> Self {
        Self { note, continued_from: None, unobserved: None, history_lost: Some(reason) }
    }
}

fn read_saved(config: &ConfigFile) -> Result<Option<Saved>> {
    super::evidence_checkpoint::read_state::<Saved>(
        &crate::daemon::state_dir(config), CHECKPOINT, &identity(config)?, CHECKPOINT_PREFIX,
    )
}

/// Saved statistics bound to the cut they were saved at. `state` is the Core
/// state there, or `gap`: the later Core cut they continue at when the
/// records between are not observed, with its state. `authenticated`: the
/// saved cut is a cut of this ledger's chain by its hash.
fn continue_saved(
    config: &Arc<ConfigFile>, saved: Saved, gap: Option<(u64, [u8; 32])>, authenticated: bool, state: &Arc<State>,
) -> Result<(Learning, Recovery)> {
    let policy = config.public_learning.as_ref().ok_or("learning requires the public policy")?;
    let Saved { sequence, chain_hash, control, public } = saved;
    let cut = (sequence, mm_core::journal::parse_hex(&chain_hash).ok_or("invalid learning checkpoint hash")?);
    let mut learning = Learning::new(Arc::clone(config))?;
    let (public, recovery) = public.resume_at(
        cut,
        &public_learner::identity(policy, &config.binding)?,
        &config.binding.contract.identity.instrument,
        policy.time_origin_ns,
        config.binding.contract.units().lot,
    )?;
    learning.public = public;
    learning.control = control;
    match gap {
        None => learning.control.resume_at(cut.0, cut.1, state)?,
        Some(later) => {
            // Across records that cannot be read the chain cannot be
            // followed from the saved cut. Unless the cut was authenticated
            // by its hash, the checkpoint is known to be this deployment's
            // only by its identity (the policy and the account binding);
            // then it must agree with every cut and count the Core state
            // itself carries as verified.
            if !authenticated
                && let Some(model) = state.model.as_deref().filter(|_| state.model_cuts_verified())
            {
                if mm_core::engine::model_publication_cuts(model).into_iter().any(|verified| {
                    verified.sequence == cut.0 && verified.chain_sha256 != chain_hash
                }) || learning.public.incumbent().is_some_and(|incumbent| {
                    incumbent.trained_through.sequence == model.market.trained_through.sequence
                        && incumbent.trained_through.chain_hash != model.market.trained_through.chain_sha256
                }) {
                    return Err("learning checkpoint names another chain than the installed model's verified cuts".into());
                }
                learning.control.continues_installed(cut.0, model)?;
            }
            learning.resume_after_gap(cut, later, state)?;
        }
    }
    Ok((learning, recovery))
}

/// Form the statistics through the Core's committed head, in this order:
/// the statistics checkpoint and every record after it; the statistics
/// checkpoint continued at the oldest later Core checkpoint, when the ledger
/// cannot give the records between; a rebuild from the retained WAL when no
/// statistics checkpoint can be continued. Returns the statistics and how
/// they were formed.
fn restore(config: &Arc<ConfigFile>, head: (u64, [u8; 32])) -> Result<(Learning, Formed)> {
    let mut refusals = Vec::new();
    // The record before the first retained one, and whether the retained WAL
    // is the whole ledger from its first record.
    let first_retained = mm_core::journal::Journal::reader(&config.core_wal, config.maximum_record_bytes)?.head();
    let reclaimed = first_retained.0 > 1 || mm_core::journal::gap(&config.core_wal)?.is_some();
    let mut saved = match read_saved(config) {
        Ok(Some(saved)) if saved.sequence <= head.0 => Some(saved),
        Ok(Some(saved)) => {
            refusals.push(format!("learning checkpoint at {} is ahead of the Core head {}", saved.sequence, head.0));
            None
        }
        Ok(None) => {
            refusals.push("no learning checkpoint".into());
            None
        }
        Err(reason) => {
            refusals.push(reason);
            None
        }
    };
    if let Some(cut) = saved.as_ref().map(|saved| (saved.sequence, saved.chain_hash.clone())) {
        let hash = mm_core::journal::parse_hex(&cut.1);
        // The retained WAL confirms or disproves the learning checkpoint when
        // it still holds the record after the saved cut: that record names
        // the chain hash of the cut. (After a handback forked at this very
        // cut it is the ledger's first record.) A cut before the first
        // retained record cannot be followed.
        let mut authenticated = false;
        // The ledger holds another record chain at the saved cut: these are
        // not this ledger's statistics, at any later cut either.
        let mut disproved = hash.is_none();
        if first_retained.0 <= cut.0 + 1 {
            let mut reader = mm_core::journal::Journal::reader(&config.core_wal, config.maximum_record_bytes)?;
            while reader.head().0 <= cut.0 && matches!(reader.verify_successor(), Ok(true)) {}
            if reader.head().0 == cut.0 + 1 {
                authenticated = hash == Some(reader.head().1);
                disproved |= !authenticated;
            }
        }
        // The Core checkpoint at the saved cut first; then the later ones,
        // oldest first: the most of the retained ledger is observed.
        let mut anchors: Vec<u64> = mm_core::checkpoint::list(&config.core_wal)?.into_iter()
            .map(|(sequence, _)| sequence)
            .filter(|sequence| *sequence > cut.0 && *sequence <= head.0)
            .collect();
        anchors.push(cut.0);
        anchors.reverse();
        for anchor in anchors {
            if disproved {
                refusals.push(format!(
                    "the learning checkpoint at {} names a chain hash this ledger does not have at that cut: \
                     it is not continued",
                    cut.0,
                ));
                break;
            }
            // An attempt that failed after it bound the statistics spent them.
            if saved.is_none() {
                saved = match read_saved(config) {
                    Ok(Some(again)) if (again.sequence, &again.chain_hash) == (cut.0, &cut.1) => Some(again),
                    _ => break,
                };
            }
            let restored = std::cell::RefCell::new(None);
            let mut other_chain = false;
            let replayed = Engine::inspect_history_after_checkpoint(
                &config.core_wal, config.maximum_record_bytes, anchor, head.0, &DECODED_EVENTS,
                |anchor_hash, state| {
                    if anchor == cut.0 && Some(anchor_hash) != hash {
                        other_chain = true;
                        return Err("Core checkpoint at the learning checkpoint cut belongs to another chain".into());
                    }
                    let saved = saved.take().ok_or("learning statistics already restored")?;
                    let gap = (anchor != cut.0).then_some((anchor, anchor_hash));
                    *restored.borrow_mut() = Some(continue_saved(config, saved, gap, authenticated, state)?);
                    Ok(())
                },
                |sequence, hash, _, before, event, after| {
                    restored.borrow_mut().as_mut().ok_or("learning statistics were not restored")?
                        .0.observe_record(sequence, hash, before, event, after)
                },
            );
            let refusal = match (replayed, restored.into_inner()) {
                (Ok((_, actual)), Some((mut learning, recovery))) if actual == head.1 => {
                    learning.recovery = recovery;
                    let unobserved = (anchor != cut.0).then(|| Unobserved {
                        after: cut.0,
                        through: anchor,
                        saved_cut_authenticated: authenticated,
                        reason: refusals.join("; "),
                    });
                    let note = match &unobserved {
                        None => format!(
                            "statistics restored at WAL record {} and replayed through {}", cut.0, head.0,
                        ),
                        Some(gap) => format!(
                            "statistics restored at WAL record {}, continued at Core checkpoint {anchor} and replayed \
                             through {}; records {}..={anchor} were not observed: {}",
                            cut.0, head.0, cut.0 + 1, gap.reason,
                        ),
                    };
                    return Ok((learning, Formed { note, continued_from: Some(cut.0), unobserved, history_lost: None }));
                }
                (Ok(_), _) => "learning replay ended on another Core chain".to_string(),
                (Err(reason), _) => reason,
            };
            refusals.push(format!("from Core checkpoint {anchor}: {refusal}"));
            disproved |= other_chain;
        }
    }
    let lost = refusals.join("; ");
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
            let note = format!("{lost}; statistics rebuilt from the retained WAL through {}", head.0);
            if reclaimed {
                // Records before the first retained one were never observed.
                learning.control.begin_without_history(&lost);
                Ok((learning, Formed::lost(note, lost)))
            } else {
                // The whole ledger from its first record: nothing is missing.
                Ok((learning, Formed { note, continued_from: None, unobserved: None, history_lost: None }))
            }
        }
        Err(reason) => Err(format!("{lost}; WAL rebuild: {reason}")),
    }
}

enum Job {
    /// A warmup fit of learning generation `.0`.
    Fit(u64, FitJob),
    /// The fitted trainer of generation `.0` replays the operations deferred
    /// during its fit, off the event thread.
    CatchUp(u64, CatchUp),
    /// A solve of statistics of learning generation `.0`.
    Solve(u64, Box<SolveJob>),
    /// Read the statistics checkpoint again: an observation failed.
    Reload,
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
        /// The command outcome counts this solve reconciled on its copy of
        /// the statistics of this learning generation.
        reconciliation: Option<(u64, CommandReconciliation)>,
    },
    Reloaded(Result<Saved>),
}

/// The latest operator status, written by the learning thread. Only the
/// newest is kept: a long solve never queues older ones behind it.
type StatusSlot = Arc<Mutex<Option<(PathBuf, Vec<u8>)>>>;

fn work(config: Arc<ConfigFile>, jobs: mpsc::Receiver<Job>, outcomes: mpsc::Sender<Outcome>, status: StatusSlot) {
    // Linux nice is per thread: the event and checkpoint threads go first.
    #[cfg(target_os = "linux")]
    super::lower_priority();
    let mut solver = ControlSolver::default();
    let status_path = crate::daemon::state_dir(&config).join(super::learner::STATUS_FILE);
    while let Ok(job) = jobs.recv() {
        let outcome = match job {
            Job::Fit(generation, fit) => {
                let _slot = super::wait_for_background_work();
                Outcome::Fit(generation, std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fit.run()))
                    .unwrap_or_else(|_| Err("public market fit panicked".into())))
            }
            Job::CatchUp(generation, job) => {
                let _slot = super::wait_for_background_work();
                Outcome::CaughtUp(generation, std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.run()))
                    .unwrap_or_else(|_| Err("public warmup catch-up panicked".into())))
            }
            Job::Solve(generation, job) => {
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
                    awaits: publication.as_ref().ok().and(solver.awaits()),
                    publication,
                    refusal: statistics.last_refusal().map(str::to_owned),
                    elapsed: started.elapsed(),
                    reconciliation: solver.take_reconciliation().map(|reconciliation| (generation, reconciliation)),
                }
            }
            Job::Reload => Outcome::Reloaded(
                read_saved(&config).and_then(|saved| saved.ok_or_else(|| "no learning checkpoint".into())),
            ),
            Job::Status => {
                let latest = status.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
                // Operator status only: a failed write leaves the older file.
                if let Some((path, bytes)) = latest {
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
    /// The learning checkpoint cut the statistics continue from. None: no
    /// checkpoint was continued and `history_lost` says why.
    #[serde(default)]
    pub continued_from: Option<u64>,
    /// Records after that checkpoint the statistics did not observe.
    #[serde(default)]
    pub unobserved: Option<Unobserved>,
    /// Why the statistics hold no history from before they were formed
    /// (rebuilt from the retained WAL, or started empty at the head).
    #[serde(default)]
    pub history_lost: Option<String>,
    /// The reconciliation of the command outcome counts (Post rejections,
    /// amend terminations) with every command the Core state retains, made
    /// once after the statistics were formed: what they held, what the
    /// retained commands give, and what those commands cannot give.
    #[serde(default)]
    pub commands: Option<CommandReconciliation>,
    pub failure: Option<String>,
    /// Observation failures after which the statistics were formed again at
    /// the Core head (from their checkpoint, or empty), and the last such
    /// failure.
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
    /// After an observation failure: the statistics checkpoint was asked
    /// for, and what came back until the statistics are formed again.
    reload_requested: bool,
    reloaded: Option<Result<Saved>>,
    status_written: Option<Instant>,
    latest: Option<Arc<Publication>>,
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
            Err(reason) => {
                let mut fresh = start_at(&config, (sequence, hash), &engine.shared_state())?;
                fresh.control.begin_without_history(&reason);
                (fresh, Formed::lost(format!("{reason}; statistics start at WAL record {sequence}"), reason))
            }
        };
        if formed.unobserved.is_some() || formed.history_lost.is_some()
            || formed.continued_from.is_some_and(|saved| engine.retained_checkpoint_hash(saved).is_none())
        {
            // The statistics checkpoint on disk is not at a Core checkpoint
            // this writer retains (it predates a handback, or was not
            // continued): write one that is at the next opportunity, so a
            // later observation failure can continue from it.
            engine.request_checkpoint();
        }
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
            reload_requested: false,
            reloaded: None,
            status_written: None,
            latest: None,
            status: LearningStatus {
                formed: formed.note,
                formation_ns: u64::try_from(forming.elapsed().as_nanos()).unwrap_or(u64::MAX),
                continued_from: formed.continued_from,
                unobserved: formed.unobserved,
                history_lost: formed.history_lost,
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
                Ok(Outcome::Solved { publication, refusal, awaits, elapsed, reconciliation }) => {
                    self.solving = false;
                    self.status.solves += 1;
                    self.status.solve_awaits = awaits.map(|awaits| format!("{awaits:?}"));
                    self.awaiting = awaits.zip(self.solve_dependencies.take());
                    // Statistics formed again since that solve began are not
                    // the ones it reconciled: their own first solve does.
                    let reconciliation = reconciliation
                        .filter(|(generation, _)| *generation == self.generation)
                        .map(|(_, reconciliation)| reconciliation);
                    let reconciled = {
                        let mut learning = self.lock();
                        learning.cost.last_solve_ns = Some(u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX));
                        learning.control.note_refusal(refusal);
                        reconciliation.filter(|_| learning.failure.is_none()).inspect(|reconciliation| {
                            learning.control.reconcile_commands(reconciliation);
                        })
                    };
                    if reconciled.is_some() {
                        self.status.commands = reconciled;
                        decided = true;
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
                Ok(Outcome::Reloaded(saved)) => self.reloaded = Some(saved),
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
            // checkpointed. Their checkpoint is read again on the learning
            // thread and continues at the current head; the records between
            // (the failed one among them) are reported as unobserved and
            // contribute nothing. Only without a checkpoint this writer can
            // authenticate do they restart empty at the head. The installed
            // model, control and protection stay as they are.
            match self.reloaded.take() {
                None if !self.reload_requested => {
                    self.jobs.send(Job::Reload).map_err(|_| "learning thread stopped")?;
                    self.reload_requested = true;
                }
                None => {}
                Some(reloaded) => {
                    let cut = (sequence, head.1);
                    let continued = reloaded.and_then(|saved| {
                        let saved_hash = mm_core::journal::parse_hex(&saved.chain_hash)
                            .ok_or("invalid learning checkpoint hash")?;
                        // The Core checkpoint of the same cut, written or
                        // resumed by this writer, or a recent cut of its chain.
                        if engine.retained_checkpoint_hash(saved.sequence) != Some(saved_hash)
                            && engine.state_sequence_at(saved.sequence, &saved_hash).is_none()
                        {
                            return Err(format!(
                                "learning checkpoint at {} is not a cut this writer retains", saved.sequence,
                            ));
                        }
                        let after = saved.sequence;
                        let gap = (cut != (after, saved_hash)).then_some(cut);
                        let (mut fresh, recovery) = continue_saved(&self.config, saved, gap, true, &state)?;
                        fresh.recovery = recovery;
                        Ok((fresh, after, gap.is_some()))
                    });
                    let formed = match continued {
                        Ok((fresh, after, gap)) => {
                            let unobserved = gap.then(|| Unobserved {
                                after, through: sequence, saved_cut_authenticated: true, reason: reason.clone(),
                            });
                            let note = format!(
                                "{reason}; statistics restored at WAL record {after} and continued at {sequence}",
                            );
                            Ok((fresh, Formed { note, continued_from: Some(after), unobserved, history_lost: None }))
                        }
                        Err(lost) => {
                            self.reloaded = Some(Err(lost.clone()));
                            start_at(&self.config, cut, &state).map(|mut fresh| {
                                let lost = format!("{reason}; {lost}");
                                fresh.control.begin_without_history(&lost);
                                let note = format!("{lost}; statistics restarted at WAL record {sequence}");
                                (fresh, Formed::lost(note, lost))
                            })
                        }
                    };
                    match formed {
                        Ok((mut fresh, formed)) => {
                            fresh.cost = learning.cost;
                            *learning = fresh;
                            self.generation += 1;
                            self.solved_inputs = None;
                            self.awaiting = None;
                            self.reload_requested = false;
                            self.reloaded = None;
                            self.status.resynchronizations += 1;
                            self.status.formed = formed.note;
                            self.status.continued_from = formed.continued_from;
                            self.status.unobserved = formed.unobserved;
                            self.status.history_lost = formed.history_lost;
                            self.status.commands = None;
                            self.status.last_resynchronized_failure = Some(reason);
                            decided = true;
                        }
                        Err(refused) => {
                            self.status.history_lost =
                                Some(format!("{reason}; restart at WAL record {sequence} refused: {refused}"));
                        }
                    }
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
            if due {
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
                self.jobs.send(Job::Solve(self.generation, Box::new(job))).map_err(|_| "learning thread stopped")?;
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
        if decided {
            // A fitted law, a started fit or restarted statistics are state
            // the next restart must not lose or repeat from an earlier window.
            engine.request_checkpoint();
        }
        Ok(self.latest.clone())
    }
}
