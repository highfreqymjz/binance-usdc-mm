//! Learning inside the Trader (final design §1–§2).
//!
//! - The event thread hands every record the Core accepts, once and in WAL
//!   order, to the observation thread through `Engine::set_observer`: the
//!   committed event with its chain position and the state it produced
//!   (the `Arc` the engine holds, not a copy). The commit path does nothing
//!   else for learning and never waits. The queue holds no more records
//!   than have ever been committed ahead of the durable head: those are the
//!   only ones the WAL cannot give. Beyond that the record is not queued
//!   and nothing is lost: the observation thread reads it from the WAL.
//! - The observation thread owns the statistics and a `Follower`, the Core
//!   state at the cut it has observed. It takes exactly the next record:
//!   from the queue, adopting the writer's own state after it, or from the
//!   durable WAL, applying it the way a restart replays. Either way it
//!   observes the (before, event, after) triple the commit path produced.
//!   It publishes the adaptive law, starts the fits and solves, and copies
//!   the statistics for a checkpoint when its cut is that checkpoint's cut.
//!   One solve runs at a time, started from the latest observed cut: a
//!   solve request is never queued behind one, and a checkpoint request
//!   replaces an older one still waiting.
//! - The learning thread runs the public warmup fit and the control solve
//!   (market law, continuation, inventory reference) over immutable
//!   snapshots: a Core state `Arc` and a copy of the statistics at its cut.
//! - Its releases reach the lifecycle through the observation thread's
//!   report; the lifecycle installs them on the event thread through the
//!   ordinary Core events, so persistence before send and replay
//!   determinism are those of every other Core event. A decision reads only
//!   the Core state (the installed model, control and market memory, all
//!   advanced by the Core's own apply at the decision's cut), never these
//!   statistics.
//! - WAL segments the observation thread has yet to read, and those after
//!   the last written statistics checkpoint, are kept while one more
//!   checkpoint interval of records still fits under the ledger's Risk
//!   budget; statistics that lose their records after that are formed
//!   again at the head and report the span as unobserved.
//! - The statistics are written beside each Core checkpoint, at its cut.
//!   A restart replays the retained records after that cut through the same
//!   observer. When the ledger no longer holds those records (a watchdog
//!   takeover handed back: the promoted ledger starts after the takeover's
//!   own checkpoints), the saved statistics continue at the oldest later
//!   Core checkpoint and the span between is reported as unobserved.
//!   Only a missing statistics checkpoint permits rebuilding from the
//!   retained WAL. Invalid checkpoints and failed observations are errors.
use super::{
    background::{self, BackgroundStatus, Kind, Shortage},
    learner::{Awaits, CommandReconciliation, ControlSolver, ExecutionInputs, LearnerState, Publication},
    public_learner::{self, CatchUp, FitJob, MarketCandidate, PublicState, Recovery, Scored},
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

use super::LEARNING_CHECKPOINT as CHECKPOINT;
const CHECKPOINT_PREFIX: &str = "trader-learning-v";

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
    /// Times the queue was full and observation continued from the WAL,
    /// and the most records the queue holds: the most ever committed ahead
    /// of the durable head.
    pub queue_overflows: u64,
    pub queue_capacity: u64,
    pub observed_records: u64,
    pub observe_total_ns: u64,
    pub observe_maximum_ns: u64,
    /// Copying the statistics for the last solve or checkpoint.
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
    recovery: Recovery,
    /// An observation failed: nothing more is observed, snapshotted or
    /// checkpointed until the host restarts the statistics at the Core head.
    /// The installed model and control stay until their own validity ends.
    failure: Option<String>,
    cost: LearningCost,
    /// Last newly applied source frame. Local decisions and installations
    /// advance the WAL but do not supply a previously missing market law.
    source_cut: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    sequence: u64,
    chain_hash: String,
    control: LearnerState,
    public: PublicState,
}

/// The statistics copied at a Core checkpoint cut.
struct SavedAtCut {
    directory: PathBuf,
    identity: String,
    saved: Saved,
}

/// The statistics at a Core checkpoint cut, for the checkpoint thread: the
/// observation thread copies them when it stands at that cut.
pub(crate) struct LearningCheckpoint {
    cut: u64,
    statistics: mpsc::Receiver<Result<Option<SavedAtCut>>>,
    flow: Arc<Flow>,
}

impl LearningCheckpoint {
    /// Write the statistics once the observation thread has reached the
    /// cut, after the Core checkpoint of that cut is written and reported.
    /// Nothing is written for a request a later one replaced, or for
    /// statistics an observation failure stopped; the outcome is in the
    /// learning status.
    pub(crate) fn write(self) {
        let Self { cut, statistics, flow } = self;
        // A dropped request was replaced by a later checkpoint's, or the
        // host is gone.
        let Ok(copied) = statistics.recv() else { return };
        // One writer at a time, and never an older cut over a newer one:
        // the files have one temporary name and one final name.
        let _writing = Flow::slot(&flow.writing);
        if cut <= flow.written.load(Ordering::Acquire) {
            return;
        }
        let written = copied.and_then(|copied| {
            let Some(SavedAtCut { directory, identity, saved }) = copied else { return Ok(false) };
            super::evidence_checkpoint::publish_state(&directory, CHECKPOINT, &identity, &saved)?;
            Ok(true)
        });
        let refusal = match written {
            Ok(true) => {
                flow.written.store(cut, Ordering::Release);
                None
            }
            Ok(false) => return,
            Err(reason) => Some(format!("statistics checkpoint at WAL record {cut}: {reason}")),
        };
        *Flow::slot(&flow.checkpoint_refusal) = refusal;
    }
}

fn identity(config: &ConfigFile) -> Result<String> {
    let policy = config.model_lifecycle.as_ref().ok_or("learning requires the model lifecycle")?;
    let public = config.public_learning.as_ref().ok_or("learning requires the public policy")?;
    mm_core::joint::controller::fingerprint(&(
        CHECKPOINT,
        super::learner::identity(policy, &config.binding)?,
        public_learner::identity(public, &config.binding)?,
    ))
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
            recovery: Recovery {
                checkpoint_loaded: false,
                wal_sequence: None,
                window_records: 0,
                incumbent_parameters_sha256: None,
            },
            failure: None,
            cost: LearningCost::default(),
            source_cut: 0,
        })
    }

    fn observe_record(
        &mut self, sequence: u64, hash: [u8; 32], before: &Arc<State>, event: &Event, after: &Arc<State>,
    ) -> Result<()> {
        if self.control.observed().as_ref() != self.public.position() {
            return Err("private and public learning WAL cuts differ".into());
        }
        if let Some((observed, observed_hash)) = self.control.observed() {
            if sequence == observed && hash == observed_hash {
                return Ok(());
            }
            if observed.checked_add(1) != Some(sequence) {
                return Err("learning record does not follow its observed WAL cut".into());
            }
        }
        self.control.track_candidate(self.public.incumbent(), before);
        self.control.observe(&self.config, sequence, hash, before, event, after)?;
        self.public.observe(&self.spec, sequence, hash, before, event, after)?;
        if let Event::EvidenceFrame(frame) | Event::EvidenceApplied { frame, .. } = event
            && before.source_sequences.get(&frame.source) != after.source_sequences.get(&frame.source)
        {
            self.source_cut = sequence;
        }
        Ok(())
    }

    /// The records after the statistics' cut up to the Core cut `cut`, whose
    /// state is `state`, were not observed: both statistics close what was
    /// open the way a restart closes it and stand at `cut`.
    fn resume_after_gap(&mut self, saved: (u64, [u8; 32]), cut: (u64, [u8; 32]), state: &Arc<State>) -> Result<()> {
        self.control.resume_after_gap(&self.config, saved, cut, state)?;
        self.public.observe(&self.spec, cut.0, cut.1, state, &Event::Restart, state)
    }

    fn observe(&mut self, sequence: u64, hash: [u8; 32], before: &Arc<State>, event: &Event, after: &Arc<State>, contract: &str) {
        if self.failure.is_some() {
            return;
        }
        let started = Instant::now();
        // Freeze only a closed training packet. The first strictly later
        // receipt is deferred by observe_record and never enters its own fit.
        // Recovery uses observe_record directly and queues no background work.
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
    /// record through it has been observed and none after it.
    fn checkpoint(&mut self, sequence: u64, hash: [u8; 32]) -> Result<Option<SavedAtCut>> {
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
        Ok(Some(SavedAtCut {
            directory: crate::daemon::state_dir(&self.config),
            identity: identity(&self.config)?,
            saved,
        }))
    }
}

/// A committed record as the commit path hands it over: the event and the
/// writer's state after it.
struct Record {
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
    /// The last record whose fsync completed: the WAL is read through it.
    durable: AtomicU64,
    /// The last record observed and the Core clock there.
    cut: AtomicU64,
    cut_clock_ns: AtomicU64,
    /// Records the observation thread has taken off the queue.
    dequeued: AtomicU64,
    /// Whether the commit path is queuing, and the most it queues. A full
    /// queue stops it; the observation thread, having emptied the queue and
    /// read the WAL, asks for records again.
    queuing: AtomicBool,
    capacity: AtomicU64,
    resume: AtomicBool,
    overflows: AtomicU64,
    stopped: AtomicBool,
    /// Statistics stopped, were formed again or could not be: for the run
    /// log, until the lifecycle takes it.
    alarm: Mutex<Option<String>>,
    /// A fitted law, a started fit or statistics formed again are state the
    /// next restart must not lose or repeat from an earlier window.
    checkpoint_requested: AtomicBool,
    /// The newest checkpoint request not yet served, and its record
    /// (`u64::MAX`: none) for the per-record check.
    checkpoint: Mutex<Option<((u64, [u8; 32]), mpsc::Sender<Result<Option<SavedAtCut>>>)>>,
    checkpoint_at: AtomicU64,
    /// The cut of the last statistics checkpoint written, and why the
    /// latest one was not.
    written: AtomicU64,
    writing: Mutex<()>,
    checkpoint_refusal: Mutex<Option<String>>,
    /// Statistics are being formed again and need a durable Core cut to
    /// form them through; the event thread answers with its durable head.
    anchor_wanted: AtomicBool,
    anchor: Mutex<Option<(u64, [u8; 32])>>,
    /// The cut of the latest Core checkpoint begun (durable when begun): a
    /// refused forming is tried again there, once per checkpoint interval.
    core_checkpoint: Mutex<Option<(u64, [u8; 32])>>,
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
// Release the reply sender before a checkpoint writer can wait forever.
struct ThreadExit(Arc<Flow>);
impl Drop for ThreadExit {
    fn drop(&mut self) {
        self.0.stopped.store(true, Ordering::Release);
        self.0.drop_checkpoint_request();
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

    /// No statistics will be copied for the waiting checkpoint request: its
    /// checkpoint thread stops waiting.
    fn drop_checkpoint_request(&self) {
        let mut waiting = Self::slot(&self.checkpoint);
        self.checkpoint_at.store(u64::MAX, Ordering::Release);
        *waiting = None;
    }

    fn alarm(&self, detail: String) {
        *Self::slot(&self.alarm) = Some(detail);
    }
}

/// The commit path's whole part in learning: hand the committed event and
/// the state after it to the observation thread if its queue has room.
fn commit_observer(records: mpsc::Sender<Record>, flow: Arc<Flow>)
    -> impl FnMut(u64, [u8; 32], Event, &Arc<State>) + Send
{
    let mut queued = 0u64;
    // Only the records ahead of the durable head need queue space.
    let mut capacity = 0u64;
    let mut queuing = true;
    move |sequence, chain_hash, event, after| {
        let ahead = sequence.saturating_sub(flow.durable.load(Ordering::Acquire));
        // A slow fsync must not permanently authorize an arbitrarily
        // large queue of Arc<State>. One slot permits direct handoff
        // before the first calibration budget is committed.
        let limit = (after.calibration_index_budget_bytes() as u64 / size_of::<Record>() as u64).max(1);
        let next = capacity.max(ahead).clamp(1, limit);
        if next != capacity {
            capacity = next;
            flow.capacity.store(capacity, Ordering::Relaxed);
        }
        if !queuing && flow.resume.swap(false, Ordering::AcqRel) {
            queuing = true;
            flow.queuing.store(true, Ordering::Relaxed);
        }
        if queuing {
            if queued - flow.dequeued.load(Ordering::Acquire) < capacity {
                let record = Record { sequence, hash: chain_hash, event, after: Arc::clone(after) };
                if records.send(record).is_err() {
                    flow.stopped.store(true, Ordering::Release);
                }
                queued += 1;
            } else {
                // Not queued and not lost: the record is in the WAL, where
                // the observation thread reads it and those after it.
                queuing = false;
                flow.queuing.store(false, Ordering::Relaxed);
                flow.resume.store(false, Ordering::Release);
                flow.overflows.fetch_add(1, Ordering::Relaxed);
            }
        }
        flow.head_clock_ns.store(after.clock_ns, Ordering::Relaxed);
        flow.head.store(sequence, Ordering::Release);
        flow.wake();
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
    let directory = crate::daemon::state_dir(config);

    super::evidence_checkpoint::read_state::<Saved>(
        &directory, CHECKPOINT, &identity(config)?, CHECKPOINT_PREFIX,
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
            // A deployment binding alone cannot establish chain ancestry.
            let model = state.model.as_deref().filter(|_| state.model_cuts_verified());
            if !authenticated && !model.is_some_and(|model| {
                mm_core::engine::model_publication_cuts(model).into_iter().any(|verified| {
                    verified.sequence == cut.0 && verified.chain_sha256 == chain_hash
                })
            }) {
                return Err("no chain proof for the reclaimed learning cut".into());
            }
            if let Some(model) = model {
                if mm_core::engine::model_publication_cuts(model).into_iter().any(|verified| {
                    verified.sequence == cut.0 && verified.chain_sha256 != chain_hash
                }) || learning.public.incumbent().is_some_and(|incumbent| {
                    incumbent.trained_through.sequence == model.market.trained_through.sequence
                        && incumbent.trained_through.chain_hash != model.market.trained_through.chain_sha256
                }) {
                    return Err("learning checkpoint conflicts with the installed model's verified cuts".into());
                }
                learning.control.continues_installed(cut.0, model)?;
            }
            learning.resume_after_gap(cut, later, state)?;
        }
    }
    Ok((learning, recovery))
}

/// A handback can replace the active WAL multiple times before the
/// learner next checkpoints. Authenticate the exact missing links using
/// immutable emergency archives. These records prove ancestry only:
/// they are never counted as observations or promoted into Core.
fn archived_ancestry(
    config: &ConfigFile, mut next: (u64, [u8; 32]), first: (u64, [u8; 32]),
) -> Result<bool> {
    use mm_core::journal::Journal;
    let root = crate::daemon::state_dir(config).join("archive");
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.to_string()),
    };
    let mut sources = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        if !entry.file_name().to_string_lossy().starts_with("handback-")
            || !entry.file_type().map_err(|e| e.to_string())?.is_dir() { continue; }
        let dir = entry.path().join("emergency");
        let path = dir.join("core.wal");
        if dir.is_symlink() || path.is_symlink() || !path.is_file() { continue; }
        let start = Journal::reader(&path, config.maximum_record_bytes)?.head();
        if start.0 < first.0 { sources.push((start, path)); }
    }
    sources.sort_unstable();
    for (start, path) in sources {
        if start.0 > next.0 { break; }
        let mut reader = Journal::reader(&path, config.maximum_record_bytes)?;
        while reader.head().0 < next.0 && reader.verify_successor()? {}
        if reader.head() != next { continue; }
        while reader.head().0 < first.0 && reader.verify_successor()? {}
        next = reader.head();
        if next.0 == first.0 { return Ok(next == first); }
    }
    Ok(false)
}

/// Only a missing checkpoint starts a new learner. Never skip a failed
/// observation by retrying at a later cut with partially observed history.
fn restore(config: &Arc<ConfigFile>, head: (u64, [u8; 32])) -> Result<(Learning, Formed, State)> {
    let path = &config.core_wal;
    let limit = config.maximum_record_bytes;
    let first = mm_core::journal::Journal::reader(path, limit)?.head();
    let reclaimed = first.0 > 1 || mm_core::journal::gap(path)?.is_some();
    if let Some(saved) = read_saved(config)? {
        let cut = saved.sequence;
        if cut > head.0 || cut == 0 {
            return Err(format!("invalid learning cut {cut} for Core head {}", head.0));
        }
        let expected = mm_core::journal::parse_hex(&saved.chain_hash).ok_or("invalid learning checkpoint hash")?;
        let checkpoints = mm_core::checkpoint::list(path)?;
        let same_cut = checkpoints.iter().find(|(at, _)| *at == cut);
        let exact = same_cut.is_some() && cut >= first.0.saturating_sub(1);
        let reconstruct = !reclaimed || checkpoints.iter().any(|(at, _)| *at < cut && *at >= first.0.saturating_sub(1));
        let anchor = if exact || reconstruct {
            cut
        } else {
            // A gap is possible only after physical reclamation.
            checkpoints.iter().map(|(at, _)| *at)
                .filter(|at| *at > cut && *at <= head.0 && *at >= first.0.saturating_sub(1))
                .min().ok_or("no retained Core checkpoint for learning recovery")?
        };
        let authenticated = if anchor == cut {
            true
        } else if let Some((_, file)) = same_cut {
            let checkpoint = mm_core::checkpoint::load(file)?;
            if checkpoint.chain_hash()? != expected {
                return Err("reclaimed learning cut conflicts with the Core checkpoint".into());
            }
            true
        } else if first.0 <= cut + 1 {
            let mut reader = mm_core::journal::Journal::reader(path, limit)?;
            while reader.head().0 <= cut {
                if !reader.verify_successor()? {
                    return Err("WAL ended before the saved learning cut".into());
                }
            }
            if reader.head().1 != expected {
                return Err("learning checkpoint belongs to another WAL chain".into());
            }
            true
        } else {
            archived_ancestry(config, (cut + 1, expected), first)?
        };
        let (mut learning, recovery, state, actual) = if !exact && anchor == cut {
            // The learning checkpoint can be newer than the last Core
            // checkpoint. Reconstruct its precise cut before observing L+1.
            let mut position = None;
            let state = Arc::new(Engine::inspect_history_through_bookmarks(
                path, limit, cut, Some(expected), &mut position, Some(&DECODED_EVENTS),
                |_| false, |_, _, _, _, _, _| Ok(()),
            )?);
            let (mut learning, recovery) = continue_saved(config, saved, None, true, &state)?;
            let (state, actual) = Engine::inspect_history_after_bookmarks(
                path, limit, Arc::unwrap_or_clone(state), (cut, expected), head.0,
                &mut position, &DECODED_EVENTS, |_| true,
                |sequence, hash, _, before, event, after| learning.observe_record(sequence, hash, before, event, after),
            )?;
            (learning, recovery, state, actual)
        } else {
            let restored = std::cell::RefCell::new(None);
            let (state, actual) = Engine::inspect_history_after_checkpoint(
                path, limit, anchor, head.0, &DECODED_EVENTS,
                |hash, state| {
                    if exact && hash != expected {
                        return Err("Core and learning checkpoints name different chains".into());
                    }
                    let gap = (anchor != cut).then_some((anchor, hash));
                    *restored.borrow_mut() = Some(continue_saved(config, saved, gap, authenticated, state)?);
                    Ok(())
                },
                |sequence, hash, _, before, event, after| {
                    restored.borrow_mut().as_mut().ok_or("learning statistics were not restored")?
                        .0.observe_record(sequence, hash, before, event, after)
                },
            )?;
            let (learning, recovery) = restored.into_inner().ok_or("missing restored statistics")?;
            (learning, recovery, state, actual)
        };
        if actual != head.1 {
            return Err("learning replay ended on another Core chain".into());
        }
        learning.recovery = recovery;
        let unobserved = (anchor != cut).then(|| Unobserved {
            after: cut, through: anchor, saved_cut_authenticated: true,
            reason: "Core history at the saved cut was reclaimed".into(),
        });
        let note = format!("statistics restored at {cut}, observed after {anchor} through {}", head.0);
        return Ok((learning, Formed { note, continued_from: Some(cut), unobserved, history_lost: None }, state));
    }
    let lost = String::from("no learning checkpoint");
    let mut learning = Learning::new(Arc::clone(config))?;
    let mut position = None;
    let rebuilt = Engine::inspect_history_through_bookmarks(
        &config.core_wal, config.maximum_record_bytes, head.0, Some(head.1), &mut position, Some(&DECODED_EVENTS),
        |_| true,
        |sequence, hash, _, before, event, after| {
            learning.observe_record(sequence, hash, before, event, after)
        },
    );
    match rebuilt {
        Ok(state) => {
            learning.recovery.wal_sequence = Some(head.0);
            let note = format!("{lost}; statistics rebuilt from the retained WAL through {}", head.0);
            if reclaimed {
                // Records before the first retained one were never observed.
                learning.control.begin_without_history(&lost);
                Ok((learning, Formed::lost(note, lost), state))
            } else {
                // The whole ledger from its first record: nothing is missing.
                Ok((learning, Formed { note, continued_from: None, unobserved: None, history_lost: None }, state))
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
    /// The status slot holds a newer operator status to write.
    Status,
}

/// What a control pass reads besides the cut it stands at: every input of
/// the model and of the reference that does not move with the cut alone.
/// While these are unchanged and the reference in force serves, another pass
/// would rebuild what is already published; the Core cut advancing is not by
/// itself a reason to solve (final design §6.2: publication driven by evidence).
#[derive(PartialEq)]
struct Dependencies {
    incumbent: Option<(String, u64, usize, bool)>,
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
    condition_leaf: Option<usize>,
    order_root: Option<String>,
    /// A round trip can leave both the touch and the net position unchanged.
    booked_trades: usize,
    last_print_id: Option<u64>,
    /// The price response's attributed trade evidence.
    impact_evidence: ([u64; 2], u64),
    model_available: bool,
    memory_formation: Option<u64>,
    /// The own-order statistics behind the command and queue laws.
    execution: ExecutionInputs,
    /// The touch counts since those behind the solver's model refute its
    /// touch laws; this holds the evidence they were refuted against.
    touch_due: Option<super::learner::TouchEvidence>,
    /// The installed model has no queue filter budget (#819: every queue
    /// law Unknown, no quote), no publication waiting to install carries
    /// one, and this host can measure one now (memory headroom observed, a
    /// time share left): a pass forms it. While no probe has formed an entry
    /// yet, this holds the ID of the Core's last public trade (the cold
    /// probe's input), so a pass that formed none is retried once a new
    /// trade arrives; once a probe has, it holds None.
    queue_filter_budget_due: Option<Option<u64>>,
    /// Equity of the current reconciled BBO cut.
    wealth: Option<mm_core::control::interval::Interval>,
}

impl Dependencies {
    fn at(
        state: &State, learning: &Learning, touch_evaluated: Option<super::learner::TouchEvidence>,
        pending: Option<&Publication>,
    ) -> Result<Self> {
        let current = learning.control.touch_evidence();
        let touch_due = match touch_evaluated {
            Some(evaluated) if evaluated.refuted_by(&current)? => Some(evaluated),
            _ => None,
        };
        Ok(Self {
            incumbent: learning.public.incumbent().map(|candidate| {
                (candidate.parameters_sha256.clone(), candidate.time_origin_ns,
                    candidate.imbalance_levels, candidate.prospective.is_some())
            }),
            candidate_stays: learning.public.incumbent().is_some_and(|candidate|
                learning.control.has_candidate_stays(candidate, state)),
            mark_receipt: learning.public.official_mark().receipt_sequence(),
            covered_mark_start: learning.public.official_mark().covered_mark_start(state),
            due_review: pending.map(|p| p.model.review_at_ns)
                .or_else(|| state.model.as_ref().map(|m| m.review_at_ns))
                .filter(|&held| state.clock_ns >= held
                    && (state.control.is_some() || pending.is_some_and(|p| p.snapshot.is_some()))
                    && learning.public.review_at_ns(state.clock_ns).is_some_and(|next| next > held)),
            touch: state.last_ticker.as_ref().map(|b| [b.bid, b.bid_quantity, b.ask, b.ask_quantity]),
            external_touch: state.external_touch().ok(),
            condition_leaf: state.control.as_ref().and_then(|s| s.continuation.released.as_ref())
                .and_then(|table| state.release_condition_leaf(table).ok()),
            order_root: state.release_order_root()?,
            booked_trades: state.ledger.trade_count(),
            last_print_id: state.last_public_trade.as_ref().map(|t| t.trade_id),
            impact_evidence: learning.public.official_mark().impact_evidence(),
            memory_formation: state.model_since_ns,
            model_available: state.model_fault.is_none() && state.model_unavailable.is_none()
                && state.model.is_some(),
            execution: learning.control.execution_inputs(state),
            touch_due,
            queue_filter_budget_due: (state.model.as_ref().is_some_and(|model| model.queue_filter_budget.is_none())
                && pending.is_none_or(|publication| publication.model.queue_filter_budget.is_none())
                && super::resource_pressure::unreserved_memory_headroom().is_some()
                && super::resource_pressure::queue_filter_share_ns(crate::runlog::apply_besides_queue_filter_p99_ns()).is_some())
                .then(|| (super::resource_pressure::queue_filter_probes() == 0)
                    .then(|| state.last_public_trade.as_ref().map(|trade| trade.trade_id)).flatten()),
            wealth: state.reconciled_economic_wealth().ok(),
        })
    }

    /// The first input that differs from `later`, by name.
    fn changed(&self, later: &Self) -> Option<&'static str> {
        [
            (self.memory_formation != later.memory_formation, "memory_formation"),
            (self.incumbent != later.incumbent, "market_law"),
            (self.model_available != later.model_available, "model_availability"),
            (!self.candidate_stays && later.candidate_stays, "candidate_stays"),
            (later.due_review.is_some() && self.due_review != later.due_review, "market_review"),
            (self.booked_trades != later.booked_trades, "booked_trades"),
            (self.touch != later.touch || self.external_touch != later.external_touch, "touch"),
            (self.impact_evidence != later.impact_evidence, "trade_attribution"),
            (self.order_root != later.order_root, "order_obligations"),
            (self.condition_leaf != later.condition_leaf, "condition_leaf"),
            (self.covered_mark_start != later.covered_mark_start, "mark_coverage"),
            (self.execution != later.execution, "execution_statistics"),
            (self.touch_due != later.touch_due, "touch_law_refuted"),
            // Becoming due, or a new trade for a cold probe that formed no
            // entry, asks for a pass; no longer due (the budget published
            // or installed) changes nothing the pass would rebuild.
            (later.queue_filter_budget_due.is_some() && self.queue_filter_budget_due != later.queue_filter_budget_due,
             "queue_filter_budget"),
            (self.wealth != later.wealth, "operating_wealth"),
        ].into_iter().find_map(|(differs, name)| differs.then_some(name))
    }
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
    /// Built rows before an explicit expansion of this same observation.
    expanding_from: Option<usize>,
    source_cut: u64,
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
    CaughtUp(u64, Result<(Scored, mm_core::joint::hawkes::Parameters)>),
    Solved {
        generation: u64,
        publication: Result<Option<Arc<Publication>>>,
        refusal: Option<String>,
        awaits: Option<Awaits>,
        /// Wall and CPU time of the pass on the learning thread, and whether
        /// it was stopped for a resource.
        measured: background::Measured,
        /// `ControlSolver::touch_evidence_evaluated` after the pass.
        touch_evaluated: Option<super::learner::TouchEvidence>,
        /// `ControlSolver::unreleased_model` after the pass.
        unreleased_model: Option<String>,
        renewal_deferred_candidate: bool,
        /// The command outcome counts this solve reconciled on its copy of
        /// the statistics of this learning generation.
        reconciliation: Option<CommandReconciliation>,
        phases: Option<super::learner::PhaseProgress>,
        /// The lots the disposal depth law must track (#407 K4/K6).
        exit_depth_required: Option<usize>,
        /// `ControlSolver::take_release_refresh` after the pass: how the
        /// release in force was refreshed (reused, or why it was solved anew).
        release_refresh: Option<mm_core::engine::RefreshOutcome>,
        /// Canonical-state measurements from the final release.
        release_metrics: Option<mm_core::engine::ReleaseMetrics>,
    },
}

/// The latest operator status, written by the learning thread. Only the
/// newest is kept: a long solve never queues older ones behind it.
type StatusSlot = Arc<Mutex<Option<(PathBuf, Vec<u8>)>>>;

fn work(
    config: Arc<ConfigFile>,
    jobs: mpsc::Receiver<Job>,
    outcomes: mpsc::Sender<Control>,
    flow: Arc<Flow>,
    status: StatusSlot,
) {
    // Lower scheduling priority without requiring an idle host.
    background::enter_learning_thread();
    let mut thread = LearningThread {
        status_path: crate::daemon::state_dir(&config).join(super::learner::STATUS_FILE),
        config, outcomes, flow, status,
        solver: ControlSolver::default(),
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
            thread.solver.evict_workspace();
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
                let Some(_slot) = background::wait_for_slot(
                    Kind::PublicFit, || flow.stopped.load(Ordering::Acquire)
                        || fit.cancelled.load(Ordering::Acquire), fit.deadline,
                    || serve_waiting(&jobs, &mut thread, None, &mut deferred),
                ) else {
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
            Job::CatchUp(generation, job) => {
                // Real observations deferred for the fitted law: their
                // replay waits for memory and a current host reading only,
                // never for the foreground, before and while it runs; a
                // waiting solve runs between replayed operations.
                let flow = Arc::clone(&thread.flow);
                let Some(_slot) = background::wait_for_slot(
                    Kind::PublicCatchUp, || flow.stopped.load(Ordering::Acquire)
                        || job.cancelled.load(Ordering::Acquire), None,
                    || serve_waiting(&jobs, &mut thread, None, &mut deferred),
                ) else {
                    if flow.stopped.load(Ordering::Acquire) { return; }
                    thread.deliver(Outcome::CaughtUp(generation, Err("depth catch-up superseded".into())));
                    continue;
                };
                let mut unit = background::Unit::begin(Kind::PublicCatchUp);
                let caught = job.run(&flow.stopped, &mut || serve_waiting(&jobs, &mut thread, Some(&mut unit), &mut deferred));
                drop(unit);
                thread.deliver(Outcome::CaughtUp(generation, caught));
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
    config: Arc<ConfigFile>,
    outcomes: mpsc::Sender<Control>,
    flow: Arc<Flow>,
    status: StatusSlot,
    status_path: PathBuf,
    solver: ControlSolver,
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
                    self.solver = ControlSolver::default();
                    self.solver_generation = generation;
                }
                let solver = &mut self.solver;
                let SolveJob { started, mut statistics, incumbent, review_at_ns, official_mark, public_service, memory_continuity_interrupted } = *job;
                let publication = solver.solve(
                    &self.config, &mut statistics, incumbent.as_ref(), review_at_ns, &official_mark, public_service,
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
                    touch_evaluated: solver.touch_evidence_evaluated(),
                    unreleased_model: solver.unreleased_model().map(str::to_owned),
                    renewal_deferred_candidate: solver.renewal_deferred_candidate(),
                    reconciliation: solver.take_reconciliation(),
                    phases: statistics.take_phase_progress(),
                    exit_depth_required: solver.take_exit_depth_required(),
                    release_refresh: solver.take_release_refresh(),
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
            Job::Fit(..) | Job::CatchUp(..) => unreachable!("fits and catch-ups run on the learning loop"),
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
    #[serde(default)]
    pub status_errors: u64,
    pub dropped_background_notes: u64,
    pub formed: String,
    /// Wall time spent forming the statistics at start (checkpoint replay
    /// or WAL rebuild).
    pub formation_ns: u64,
    /// The learning checkpoint cut the statistics continue from. None: no
    /// checkpoint was continued and `history_lost` says why.
    pub continued_from: Option<u64>,
    /// Records after that checkpoint the statistics did not observe.
    pub unobserved: Option<Unobserved>,
    /// Why the statistics hold no history from before they were formed
    /// (rebuilt from a retained WAL suffix).
    pub history_lost: Option<String>,
    /// The reconciliation of the command outcome counts (Post rejections,
    /// amend terminations) with every command the Core state retains, made
    /// once after the statistics were formed: what they held, what the
    /// retained commands give, and what those commands cannot give.
    pub commands: Option<CommandReconciliation>,
    pub failure: Option<String>,
    /// Observation failures after which the statistics were formed again at
    /// the Core head (from their checkpoint, or empty), and the last such
    /// failure.
    pub resynchronizations: u64,
    pub last_resynchronized_failure: Option<String>,
    /// The cut of the last statistics checkpoint written in this run (or
    /// continued from at its start), and why the latest one was not written.
    pub checkpoint_through: Option<u64>,
    pub checkpoint_refusal: Option<String>,
    /// The commit path's queue was full and the observation thread is
    /// reading the WAL until it has caught up.
    pub reading_wal: bool,
    pub fit_running: bool,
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
    /// How the last pass refreshed the release in force, and the passes by
    /// refresh outcome (`RefreshOutcome`: Reused, MayChange, CoverageMiss,
    /// Unbounded, Capped), since start.
    pub last_release_refresh: Option<mm_core::engine::RefreshOutcome>,
    pub release_refreshes: BTreeMap<String, u64>,
    /// The most atoms a deep installation's level law took in the last
    /// solved release, and the most since start (deep reactions:
    /// `market_events::untracked_level`, about 6√(α/κ)+1 atoms each).
    pub last_level_law_atoms: Option<usize>,
    pub largest_level_law_atoms: usize,
    /// Coverage at solve time, bound to the offered snapshot, or to the
    /// installed snapshot when a model-only publication leaves it in force.
    pub release_metrics_snapshot_sha256: Option<String>,
    pub release_metrics: Option<mm_core::engine::ReleaseMetrics>,
    /// The fill forecast counts of the statistics at the last pass (by
    /// cause and exact queue leaves; cumulative), with the orders whose
    /// corrected forecast stood without its tilt response.
    pub(crate) forecast: super::learner::ForecastCounts,
    /// The private fill price tilt of the statistics at the last pass.
    pub price_tilt: PriceTiltReading,
}

/// The private fill price tilt as the Learner holds it (final design §3,
/// `learner::price_tilt`): what the next publication carries (θ per side,
/// 1/(lot·tick), zero until the window fit is identified; the matured
/// labels per side behind it) and θ̂ before shrinkage.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PriceTiltReading {
    pub fitted: Option<mm_core::control::model::FillPriceResidualLaw>,
    pub raw: Option<[f64; 2]>,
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
    /// The learning status but for the backlog and the checkpoint outcome,
    /// which the event thread reads from `Flow`.
    status: LearningStatus,
    /// Why the last pass could not start or collect background work.
    refusal: Option<String>,
    latest: Option<Arc<Publication>>,
}

/// The observation thread's state: the statistics, its copy of the Core
/// state at the cut they stand at, and the background work it starts.
struct Driver {
    replay_deferred: bool,
    config: Arc<ConfigFile>,
    /// The public learner identity of this configuration.
    contract: String,
    learning: Learning,
    follower: Follower,
    /// A queued record that waits for the records before it to be durable.
    held: Option<Record>,
    /// The statistics an observation failure stopped are being formed
    /// again: a durable cut was asked for (`Asked`), or forming them
    /// through the cut `Refused.0` was refused and waits for a later Core
    /// checkpoint cut.
    forming: Forming,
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
    /// `ControlSolver::touch_evidence_evaluated` after the last pass.
    touch_evaluated: Option<super::learner::TouchEvidence>,
    /// `ControlSolver::unreleased_model` after the last pass, and the one a
    /// pass has already been started for.
    unreleased_model: Option<String>,
    unreleased_model_tried: Option<String>,
    /// Whether the running pass was started as a renewal.
    renewing: bool,
    /// The installed control last seen (active publication cut and end).
    watched_control: Option<(u64, u64)>,
    requests: SolveRequests,
    status_written: Option<Instant>,
    decided: bool,
    status: LearningStatus,
    latest: Option<Arc<Publication>>,
    flow: Arc<Flow>,
}

#[derive(Clone, Copy, PartialEq)]
enum Forming {
    Idle,
    /// `.0`: an earlier cut was refused since the statistics stopped.
    Asked(bool),
    Refused(u64),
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

/// The record `cut` has been observed: publish the cut and serve a
/// checkpoint request that waits for it.
fn observed(learning: &mut Learning, flow: &Flow, cut: (u64, [u8; 32]), state: &State) {
    flow.cut_clock_ns.store(state.clock_ns, Ordering::Relaxed);
    flow.cut.store(cut.0, Ordering::Release);
    serve_checkpoint(learning, flow, cut);
}

/// Copy the statistics for the waiting checkpoint request if its cut is
/// `cut`. A request for an earlier cut can no longer be served (the
/// statistics were formed again past it) and is dropped.
fn serve_checkpoint(learning: &mut Learning, flow: &Flow, cut: (u64, [u8; 32])) {
    if flow.checkpoint_at.load(Ordering::Acquire) > cut.0 {
        return;
    }
    let mut waiting = Flow::slot(&flow.checkpoint);
    if waiting.as_ref().is_none_or(|(wanted, _)| wanted.0 > cut.0) {
        return;
    }
    flow.checkpoint_at.store(u64::MAX, Ordering::Release);
    let Some((wanted, statistics)) = waiting.take() else { return };
    drop(waiting);
    if wanted == cut {
        // A checkpoint thread that gave up no longer reads this.
        let _ = statistics.send(learning.checkpoint(cut.0, cut.1));
    }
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
            Awaits::MarketLaw => true,
            Awaits::MarketMemory => state.market.as_ref().is_none_or(|m| m.degraded.is_some())
                && state.control.is_none() && state.ledger.position == 0
                && state.active_orders().len() == 0 && state.pending_commands().next().is_none(),
            Awaits::MarketStays => state.model.is_some() && state.model_cuts_verified()
                && !self.learning.control.has_stays(state),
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

    /// The follower cannot continue: the statistics stop where it stands
    /// and are formed again at the Core head.
    fn stop(&mut self, reason: String) {
        let sequence = self.follower.cut().0;
        self.learning.failure.get_or_insert(format!("Core follower stopped after WAL record {sequence}: {reason}"));
    }

    /// Read the durable WAL after the follower's cut through `through`,
    /// observing each record. Returns whether any was read.
    fn read(&mut self, through: u64) -> bool {
        let through = through.min(self.flow.durable.load(Ordering::Acquire));
        let before = self.follower.cut().0;
        if through <= before {
            return false;
        }
        // A replay of history yields to authoritative processing.
        if background::replay_blocked() {
            self.replay_deferred = true;
            return false;
        }
        let (learning, flow, contract) = (&mut self.learning, &*self.flow, &self.contract);
        let read = self.follower.read_through(
            &self.config.core_wal, self.config.maximum_record_bytes, through, &DECODED_EVENTS,
            |sequence, hash, before, event, after| {
                learning.observe(sequence, hash, before, event, after, contract);
                observed(learning, flow, (sequence, hash), after);
                Ok(())
            },
        );
        if let Err(reason) = read {
            self.stop(reason);
        }
        self.follower.cut().0 > before
    }

    /// Observe a queued record if it is the next one, with the writer's own
    /// state after it. A later record waits (`held`) until the records
    /// before it are read from the WAL; an earlier one was read there
    /// already. Returns whether any record was observed on the way.
    fn take(&mut self, record: Record) -> bool {
        self.flow.dequeued.fetch_add(1, Ordering::Release);
        self.offer(record)
    }

    fn offer(&mut self, record: Record) -> bool {
        if self.learning.failure.is_some() {
            // Statistics stopped by a failure observe nothing more; those
            // formed in their place start at a later cut.
            return false;
        }
        let started = self.follower.cut().0;
        if record.sequence <= started {
            return false;
        }
        if record.sequence > started + 1 {
            self.read(record.sequence - 1);
            if self.learning.failure.is_some() || self.follower.cut().0 + 1 != record.sequence {
                let progressed = self.follower.cut().0 > started;
                self.held = Some(record);
                return progressed;
            }
        }
        let Record { sequence, hash, event, after } = record;
        if let Some(before) = self.follower.adopt(sequence, hash, Arc::clone(&after)) {
            self.learning.observe(sequence, hash, &before, &event, &after, &self.contract);
            observed(&mut self.learning, &self.flow, (sequence, hash), &after);
        }
        self.follower.cut().0 > started
    }

    /// Finished work of the learning thread.
    fn outcome(&mut self, outcome: Outcome) -> Result<()> {
        match outcome {
            Outcome::Fit(generation, outcome) => {
                // A fit of statistics since formed again has no adoption state.
                if generation != self.generation {
                    return Ok(());
                }
                // A fitted law is caught up on the learning thread first,
                // while the records that keep arriving are deferred here.
                match self.learning.public.catch_up(outcome) {
                    Ok(Some(job)) => {
                        self.jobs.send(Job::CatchUp(self.generation, job)).map_err(|_| "learning thread stopped")?;
                    }
                    Ok(None) => self.decided = true,
                    Err(reason) => {
                        self.learning.failure.get_or_insert(format!("public warmup adoption: {reason}"));
                        self.decided = true;
                    }
                }
            }
            Outcome::CaughtUp(generation, caught_up) => {
                if generation != self.generation {
                    return Ok(());
                }
                if let Err(reason) = self.learning.public.adopt(caught_up, &self.flow.stopped) {
                    self.learning.failure.get_or_insert(format!("public warmup adoption: {reason}"));
                }
                self.decided = true;
            }
            Outcome::Solved {
                generation, publication, refusal, awaits, measured,
                touch_evaluated, unreleased_model, renewal_deferred_candidate, reconciliation, phases, exit_depth_required, release_refresh, release_metrics,
            } => {
                self.solving = false;
                if generation != self.generation || self.learning.failure.is_some() {
                    self.renewing = false;
                    return Ok(());
                }
                if let Some(progress) = phases {
                    self.learning.control.apply_phase_progress(progress)?;
                }
                self.status.solves += 1;
                self.status.solve_awaits = awaits.map(|awaits| format!("{awaits:?}"));
                self.awaiting = awaits.filter(|_| self.solved.is_some());
                // The pass consumed the touch laws' refutation it was started
                // on if its model now stands on later counts; a model it
                // could not rebuild leaves the refutation as it was judged.
                if self.touch_evaluated != touch_evaluated && let Some(last) = &mut self.solved {
                    last.dependencies.touch_due = None;
                }
                self.touch_evaluated = touch_evaluated;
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
                        self.status.last_level_law_atoms = Some(metrics.level_law_atoms);
                        self.status.largest_level_law_atoms = self.status.largest_level_law_atoms.max(metrics.level_law_atoms);
                        self.status.release_metrics = Some(metrics);
                        self.status.release_metrics_snapshot_sha256 = Some(key.clone());
                    } else if let Some(key) = &self.status.release_metrics_snapshot_sha256 {
                        // A failed attempt does not replace a release. Keep
                        // coverage only for the same offered or installed table.
                        let retained = digest.map_or_else(
                            || self.follower.state().is_ok_and(|state| {
                                state.applicable_installed_control(state.clock_ns)
                                    .and_then(|control| control.sha256()).is_ok_and(|sha| sha == *key)
                            }),
                            |sha| sha == key,
                        );
                        if !retained {
                            self.status.last_level_law_atoms = None;
                            self.status.release_metrics = None;
                            self.status.release_metrics_snapshot_sha256 = None;
                        }
                    }
                }
                if let Some(refresh) = release_refresh {
                    self.status.last_release_refresh = Some(refresh);
                    *self.status.release_refreshes.entry(format!("{refresh:?}")).or_default() += 1;
                }
                if let Some(lots) = exit_depth_required {
                    self.learning.control.require_exit_depth(lots);
                }
                if let Some(reconciliation) = reconciliation.filter(|_| self.learning.failure.is_none()) {
                    self.learning.control.reconcile_commands(&reconciliation);
                    self.status.commands = Some(reconciliation);
                    self.decided = true;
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

    /// An observation failed: the statistics since their last complete cut
    /// are not a learning cut, and none of them is published or
    /// checkpointed. They are formed again here, through the durable cut
    /// the event thread names, the way a start forms them (`form`): from
    /// their checkpoint and the records after it where those can be
    /// observed, across a reported gap where they cannot, and empty at the
    /// cut when nothing on disk can be continued. A cut they cannot be
    /// formed through at all (its records could not be read) is tried again
    /// at the next Core checkpoint cut: nothing here stops for good. The installed
    /// model, control and protection stay as they are. Returns whether
    /// statistics were formed.
    fn form_again(&mut self) -> bool {
        let Some(reason) = self.learning.failure.clone() else { return false };
        match self.forming {
            Forming::Idle => {
                self.flow.alarm(format!("statistics stopped: {reason}"));
                self.flow.drop_checkpoint_request();
                self.flow.anchor_wanted.store(true, Ordering::Release);
                self.forming = Forming::Asked(false);
                return false;
            }
            Forming::Refused(through) => {
                // Tried again at the next Core checkpoint cut, whose state is
                // read from that checkpoint once written (or the one before
                // it and the WAL between): a refusal that persists costs one
                // attempt per checkpoint interval.
                let next = *Flow::slot(&self.flow.core_checkpoint);
                let Some(cut) = next.filter(|cut| cut.0 > through) else { return false };
                self.forming = Forming::Asked(true);
                *Flow::slot(&self.flow.anchor) = Some(cut);
            }
            Forming::Asked(_) => {}
        }
        if background::replay_blocked() {
            self.replay_deferred = Flow::slot(&self.flow.anchor).is_some();
            return false;
        }
        let Some(cut) = Flow::slot(&self.flow.anchor).take() else { return false };
        let formed = restore(&self.config, cut)
            .map(|(fresh, formed, state)| (fresh, formed, Arc::new(state)))
            .and_then(|(fresh, formed, state)| Ok((fresh, formed, Follower::at(Arc::clone(&state), cut)?, state)));
        match formed {
            Ok((mut fresh, formed, follower, state)) => {
                fresh.cost = self.learning.cost;
                self.learning = fresh;
                self.follower = follower;
                // A queued record at or before the new cut is not observed
                // again, and one after a gap waits for the WAL.
                self.held = None;
                self.generation += 1;
                self.latest = None;
                self.status.solve_awaits = None;
                self.status.release_metrics = None;
                self.status.release_metrics_snapshot_sha256 = None;
                self.status.last_level_law_atoms = None;
                self.solved = None;
                self.awaiting = None;
                self.touch_evaluated = None;
                self.unreleased_model = None;
                self.unreleased_model_tried = None;
                self.forming = Forming::Idle;
                self.status.resynchronizations += 1;
                self.status.formed = format!("{reason}; {}", formed.note);
                self.status.continued_from = formed.continued_from;
                self.status.unobserved = formed.unobserved;
                self.status.history_lost = formed.history_lost;
                self.status.commands = None;
                self.status.last_resynchronized_failure = Some(reason);
                self.decided = true;
                self.flow.alarm(format!("statistics formed again: {}", self.status.formed));
                observed(&mut self.learning, &self.flow, cut, &state);
                true
            }
            Err(refused) => {
                let refusal = format!(
                    "{reason}; forming at WAL record {} refused: {refused}; it is tried again at the next Core checkpoint",
                    cut.0,
                );
                // Reported once per stop; the status carries each retry.
                if self.forming == Forming::Asked(false) {
                    self.flow.alarm(format!("statistics not formed: {refusal}"));
                }
                self.status.history_lost = Some(refusal);
                self.forming = Forming::Refused(cut.0);
                false
            }
        }
    }

    /// Start what is due at the cut the statistics stand at.
    fn start_due(&mut self) -> Result<()> {
        if self.learning.failure.is_none() {
            self.decided |= self.learning.public.take_publication_changed();
            if let Some(fit) = self.learning.ready_fit.take() {
                let fit = (*fit).with_budget();
                self.jobs.send(Job::Fit(self.generation, fit)).map_err(|_| "learning thread stopped")?;
                self.decided = true;
            }
        }
        self.start_control()
    }

    // On recovery of host resources retry only the outstanding request.
    // Replaying the public fit or scoring an unchanged receipt is invalid.
    fn start_control(&mut self) -> Result<()> {
        // The continuation and its release stand at a cut with a confirmed
        // position and granted account health: the solve waits for one. The
        // statistics and the Core state are those of the same cut, the
        // follower's; a solve never reads a later state than its statistics.
        // The need for a pass is judged here, on this thread, once per pass
        // over the records: never on the event thread.
        let state = Arc::clone(self.follower.state()?);
        let confirmed = state.position_confirmed && state.health.is_some();
        if self.learning.failure.is_none() && confirmed
            && let Some(cut) = self.learning.control.observed()
            && cut == self.follower.cut()
        {
            let judging = Instant::now();
            let now_ns = state.clock_ns;
            // A held release is not dropped at its model's review time: the
            // review bounds no use, and the release's own H is checked at
            // installation.
            let dependencies = Dependencies::at(
                &state, &self.learning, self.touch_evaluated, self.latest.as_deref(),
            )?;
            let installed = state.applicable_installed_control(now_ns);
            let lead_ns = self.flow.renewal_lead_ns.load(Ordering::Acquire);
            let reference = Reference::at(&state, &installed, self.latest.as_deref(), lead_ns);
            Self::watch(
                &mut self.status.reference, &mut self.watched_control, &mut self.requests.notes, self.solving,
                &state, &installed, reference,
            );
            // What makes a pass due. An input the last pass did not read at
            // its value now; a newer model the solver holds without a control
            // of its own (once per model: the renewal put the bundle in force
            // first); or a reference that needs its successor, at each newer
            // cut until one is installed. While a refusal waits for an input
            // (`Awaits`), a newer cut alone cannot change it.
            let awaiting = self.awaiting.is_some_and(|awaits| self.awaiting_holds(awaits, &state));
            let trigger = match &self.solved {
                None => Some("first"),
                // Recovery can reform the same memory basis between two
                // observations. A price-response wait must not suppress
                // the one solve that renews its prehistory evidence.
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
                        // Expand only after installation. A pending successor
                        // should reach the writer before another pass can
                        // replace it. Never spin on the same observation.
                        // Do not let repeatedly installing a Keep-only table
                        // drive another identical pass without a source update.
                        // A changed dependency above still requests a solve.
                        Reference::Serving if last.reference == Reference::Serving
                            && last.source_cut == self.learning.source_cut
                            && self.status.release_metrics.is_some_and(|m| m.candidates_valued == 0
                                && m.stages.next_search.is_none()
                                && (m.stages.graph_blocked_candidates == m.candidates_total
                                    || (m.stages.graph_blocked_candidates + m.stages.unbuilt_candidate_roots == m.candidates_total
                                        && last.expanding_from.is_some_and(|built| m.stages.ordinary_built_rows <= built)))) => None,
                        Reference::Serving if installed.as_ref().is_ok_and(|control|
                            control.continuation.released.as_ref().is_some_and(|table| table.needs_expansion())
                            && Reference::pending(&state, self.latest.as_deref()).is_none()) => Some("expansion"),
                        Reference::Serving => None,
                        Reference::RenewalDue => Some("renewal"),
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
                    if self.renewing && let Ok(control) = &installed {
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
                        memory_continuity_interrupted: self.learning.control.take_memory_continuity_interrupted(),
                        statistics: self.learning.control.snapshot_at(Arc::clone(&state))?,
                        incumbent: self.learning.public.incumbent().cloned(),
                        review_at_ns: self.learning.public.review_at_ns(now_ns),
                        official_mark,
                        public_service: self.learning.public.public_service_law(),
                    };
                    self.learning.note_snapshot(started);
                    self.jobs.send(Job::Solve(self.generation, Box::new(job))).map_err(|_| "learning thread stopped")?;
                    self.solving = true;
                    let expanding_from = self.status.release_metrics
                        .filter(|_| trigger == "expansion")
                        .map(|metrics| metrics.stages.ordinary_built_rows);
                    self.solved = Some(Solved {
                        expanding_from, source_cut: self.learning.source_cut, cut, dependencies, reference,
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
            let encoded = self.learning.public.status(&self.contract, &self.learning.recovery);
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
        self.status.forecast = self.learning.control.forecast_counts();
        let (fitted, raw) = self.learning.control.price_tilt_reading();
        self.status.price_tilt = PriceTiltReading { fitted: Some(fitted), raw };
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
        let report = Arc::new(Report { status: self.status.clone(), refusal, latest: self.latest.clone() });
        *Flow::slot(&self.flow.report) = report;
        if std::mem::take(&mut self.decided) {
            self.flow.checkpoint_requested.store(true, Ordering::Release);
        }
    }

    /// Follow the commit path. A pass covers the records committed when it
    /// began, from the queue and, behind it, from the WAL; then it starts
    /// what is due and reports, so a commit path that stays ahead still
    /// gets its publications, solves and reports at the cut reached. With
    /// nothing to do the thread sleeps until the event thread or the
    /// learning thread wakes it.
    fn run(mut self, records: mpsc::Receiver<Record>, control: mpsc::Receiver<Control>) {
        // This thread keeps the event thread's priority: it does the
        // observation the commit path did inline, and at a lower one a busy
        // solve would hold it back.
        let mut initial = true;
        loop {
            self.flow.notified.swap(false, Ordering::Acquire);
            if self.flow.stopped.load(Ordering::Acquire) { return; }
            let target = self.flow.head.load(Ordering::Acquire);
            // A restored cut may already support its first publication.
            let mut progressed = std::mem::take(&mut initial);
            let mut refusal = None;
            // A checkpoint of the cut this thread stands at is copied
            // before any later record is taken; stopped statistics have
            // none to copy, and the request's thread does not wait for them.
            if self.learning.failure.is_none() {
                serve_checkpoint(&mut self.learning, &self.flow, self.follower.cut());
            } else if self.flow.checkpoint_at.load(Ordering::Acquire) != u64::MAX {
                self.flow.drop_checkpoint_request();
            }
            loop {
                match control.try_recv() {
                    Ok(Control::Stop) | Err(mpsc::TryRecvError::Disconnected) => {
                        self.flow.drop_checkpoint_request();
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
            self.replay_deferred = false;
            progressed |= self.form_again();
            if let Some(record) = self.held.take() {
                progressed |= self.offer(record);
            }
            let mut emptied = false;
            while self.held.is_none() && self.follower.cut().0 < target {
                match records.try_recv() {
                    Ok(record) => progressed |= self.take(record),
                    Err(_) => {
                        emptied = true;
                        break;
                    }
                }
            }
            if emptied && self.learning.failure.is_none() {
                // Behind an empty queue: the commit path stopped queuing.
                // Read what is durable and ask for records again; those
                // committed meanwhile are a gap the next queued record
                // closes from the WAL.
                progressed |= self.read(target);
                // Catching up exactly is also a reason to resume.
                // A gap before the next queued record is closed by offer.
                self.flow.resume.store(true, Ordering::Release);
            }
            let retry = !self.solving && !self.requests.deferred_by.is_empty()
                && self.learning.failure.is_none();
            if !progressed && (!retry || background::shortage().is_some()) {
                background::observation_turn(None);
                // A library call can consume a park token. Recheck the
                // persistent notification before blocking for new work.
                if !self.flow.notified.load(Ordering::Acquire) {
                    if retry || self.replay_deferred {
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
            // Background work yields while this pass ended short of the
            // records committed when it began: the observation thread is
            // behind, by the Core clock between the head and its cut.
            background::observation_turn((self.follower.cut().0 < target).then(|| {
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
        self.flow.drop_checkpoint_request();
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

    /// Form the statistics through the Core head, start the observation and
    /// learning threads and attach the observer. Call before any other
    /// record is applied in this run.
    pub(crate) fn start(config: Arc<ConfigFile>, engine: &mut Engine) -> Result<Self> {
        super::resource_pressure::start_observer();
        engine.commit_pending()?;
        let (sequence, hash) = engine.committed_watermark();
        let hash = mm_core::journal::parse_hex(&hash).ok_or("invalid Core head hash")?;
        let policy = config.public_learning.as_ref().ok_or("learning requires the public policy")?;
        let contract = public_learner::identity(policy, &config.binding)?;
        let forming = Instant::now();
        // The Core state `restore` replayed to is the engine's own.
        let (learning, formed, _) = restore(&config, (sequence, hash))?;
        if formed.unobserved.is_some() || formed.history_lost.is_some()
            || formed.continued_from.is_some_and(|saved| engine.retained_checkpoint_hash(saved).is_none())
        {
            // The statistics checkpoint on disk is not at a Core checkpoint
            // this writer retains (it predates a handback, or was not
            // continued): write one that is at the next opportunity, so a
            // later observation failure can continue from it.
            engine.request_checkpoint();
        }
        let state = engine.shared_state();
        let flow = Arc::new(Flow::default());
        flow.head.store(sequence, Ordering::Release);
        flow.head_clock_ns.store(state.clock_ns, Ordering::Release);
        flow.durable.store(sequence, Ordering::Release);
        flow.cut.store(sequence, Ordering::Release);
        flow.cut_clock_ns.store(state.clock_ns, Ordering::Release);
        flow.checkpoint_at.store(u64::MAX, Ordering::Release);
        // The WAL after the statistics checkpoint the run continued from is
        // what a restart replays; without one nothing is reclaimed before
        // the first is written.
        flow.written.store(formed.continued_from.unwrap_or(0), Ordering::Release);
        let status = LearningStatus {
            formed: formed.note,
            formation_ns: u64::try_from(forming.elapsed().as_nanos()).unwrap_or(u64::MAX),
            continued_from: formed.continued_from,
            unobserved: formed.unobserved,
            history_lost: formed.history_lost,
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
                work(worker_config, receiver, worker_outcomes, worker_flow, worker_status)
            })
            .map_err(|error| format!("learning thread: {error}"))?;
        let driver = Driver {
            config,
            contract,
            learning,
            follower: Follower::at(state, (sequence, hash))?,
            replay_deferred: false,
            held: None,
            forming: Forming::Idle,
            generation: 0,
            jobs,
            status_slot,
            solving: false,
            solved: None,
            awaiting: None,
            touch_evaluated: None,
            unreleased_model: None,
            unreleased_model_tried: None,
            renewing: false,
            watched_control: None,
            requests: SolveRequests::default(),
            status_written: None,
            decided: false,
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
        flow.queuing.store(true, Ordering::Release);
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

    /// The statistics at a Core checkpoint cut, for its checkpoint thread:
    /// the observation thread copies them when it stands at `cut`. An older
    /// request still waiting is replaced: only the newest cut is copied.
    pub(crate) fn checkpoint(&self, cut: (u64, [u8; 32])) -> LearningCheckpoint {
        *Flow::slot(&self.flow.core_checkpoint) = Some(cut);
        let (reply, statistics) = mpsc::channel();
        // Without an observation thread the request is dropped here and
        // its checkpoint thread does not wait.
        {
            let mut waiting = Flow::slot(&self.flow.checkpoint);
            if !self.stopped() {
                *waiting = Some((cut, reply));
                self.flow.checkpoint_at.store(cut.0, Ordering::Release);
            }
        }
        self.flow.wake();
        LearningCheckpoint { cut: cut.0, statistics, flow: Arc::clone(&self.flow) }
    }

    /// The last record whose WAL segment may be reclaimed: the observation
    /// thread still reads from its cut on, and a restart replays from the
    /// last written statistics checkpoint.
    pub(crate) fn reclaim_through(&self) -> u64 {
        self.flow.cut.load(Ordering::Acquire).saturating_sub(1).min(self.flow.written.load(Ordering::Acquire))
    }

    /// Tell the observation thread what is durable, answer its request for
    /// a durable cut, read its report and return the latest release for the
    /// lifecycle to install. Nothing here waits for that thread.
    pub(crate) fn tick(&mut self, engine: &mut Engine) -> Result<Option<Arc<Publication>>> {
        let flow = &self.flow;
        if flow.stopped.load(Ordering::Acquire) {
            return Err("observation thread stopped".into());
        }
        let durable = engine.durable_sequence();
        if flow.durable.swap(durable, Ordering::AcqRel) != durable {
            flow.wake();
        }
        if flow.anchor_wanted.swap(false, Ordering::AcqRel) {
            let (sequence, hash) = engine.committed_watermark();
            *Flow::slot(&flow.anchor) =
                Some((sequence, mm_core::journal::parse_hex(&hash).ok_or("invalid Core head hash")?));
            flow.wake();
        }
        let head = engine.chain_head();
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
        if flow.checkpoint_requested.swap(false, Ordering::AcqRel) {
            engine.request_checkpoint();
        }
        let cut = flow.cut.load(Ordering::Acquire);
        let records = head.0.saturating_sub(1).saturating_sub(cut);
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
        let written = flow.written.load(Ordering::Acquire);
        self.status.checkpoint_through = (written > 0).then_some(written);
        if let Ok(refusal) = flow.checkpoint_refusal.try_lock() {
            self.status.checkpoint_refusal.clone_from(&refusal);
        }
        if let Ok(mut alarm) = flow.alarm.try_lock()
            && alarm.is_some()
        {
            self.alarm = alarm.take();
        }
        self.status.status_errors = flow.status_errors.load(Ordering::Relaxed);
        self.status.reading_wal = !flow.queuing.load(Ordering::Relaxed);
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
        if let Some(refusal) = &self.report.refusal {
            return Err(refusal.clone());
        }
        Ok(self.report.latest.clone())
    }
}
