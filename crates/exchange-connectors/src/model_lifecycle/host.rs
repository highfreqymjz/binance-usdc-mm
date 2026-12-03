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
    background::{self, BackgroundStatus, Kind, Need, Shortage},
    learner::{self, Awaits, CommandReconciliation, ControlSolver, ExecutionInputs, LearnerState, Publication},
    public_learner::{self, CatchUp, FitJob, MarketCandidate, PublicState, Recovery, Scored},
    *,
};
use crate::daemon::ConfigFile;
use mm_core::control::snapshot::ControlSnapshot;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Mutex, mpsc},
    time::Instant,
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

/// What a control pass reads besides the cut it stands at: every input of
/// the model and of the reference that does not move with the cut alone.
/// While these are unchanged and the reference in force serves, another pass
/// would rebuild what is already published; the Core cut advancing is not by
/// itself a reason to solve (final design K0, K5).
#[derive(PartialEq)]
struct Dependencies {
    /// The public market law (parameters and the cut it is trained through).
    incumbent: Option<(String, CoreWatermark)>,
    /// A decision asked for a reference with evidence through this cut.
    refresh: Option<mm_core::control::model::Watermark>,
    official_mark_law: Option<String>,
    model_available: bool,
    /// The own-order statistics behind the command and queue laws.
    execution: ExecutionInputs,
    /// The touch laws' publication step is due against the touch-shift
    /// count behind the solver's model, which this holds.
    touch_due: Option<u64>,
    /// The operating constraint prices (multipliers).
    constraints: Option<mm_core::control::reward::OperatingConstraints>,
}

impl Dependencies {
    fn at(state: &State, learning: &Learning, minimum_records: u64, touch_evaluated: Option<u64>) -> Self {
        Self {
            incumbent: learning.public.incumbent().map(|candidate| {
                (candidate.parameters_sha256.clone(), candidate.trained_through.clone())
            }),
            refresh: learning.control.continuation_refresh_through().cloned(),
            official_mark_law: learning.public.official_mark().frozen_sha256().map(str::to_owned),
            model_available: state.model_fault.is_none() && state.model_unavailable.is_none(),
            execution: learning.control.execution_inputs(),
            touch_due: touch_evaluated.filter(|&evaluated| {
                public_learner::cadence_due(learning.control.touch_shifts(), evaluated, minimum_records)
            }),
            constraints: learning.control.constraints().cloned(),
        }
    }

    /// The first input that differs from `later`, by name.
    fn changed(&self, later: &Self) -> Option<&'static str> {
        [
            (self.incumbent != later.incumbent, "market_law"),
            (self.refresh != later.refresh, "decision_refresh"),
            (self.official_mark_law != later.official_mark_law, "official_mark_law"),
            (self.model_available != later.model_available, "model_availability"),
            (self.execution != later.execution, "execution_statistics"),
            (self.touch_due != later.touch_due, "touch_law_cadence"),
            (self.constraints != later.constraints, "constraint_prices"),
        ].into_iter().find_map(|(differs, name)| differs.then_some(name))
    }
}

/// What the reference in force can do for the fast path at the current cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reference {
    /// Applicable at the current facts and not yet due for renewal.
    Serving,
    /// Applicable, and half of what it covers has passed: its successor is
    /// solved now so that it installs before this one ends.
    RenewalDue,
    /// None installed, or the installed one does not apply here: outside
    /// its validity, or the current facts (Funding window or rate, funded
    /// inventory lattice, displayed touch) left the domain it priced.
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

    fn of(control: &ControlSnapshot, state: &State) -> Self {
        if !learner::prices_touch(control, state) {
            Self::Unserved
        } else if control.renewal_due(state.clock_ns) {
            Self::RenewalDue
        } else {
            Self::Serving
        }
    }

    /// The installed control, or else a release that is in publication
    /// order, applies at the current facts and only waits for the lifecycle
    /// to install it: solving again would not install it sooner.
    fn at(state: &State, installed: &Result<&ControlSnapshot>, release: Option<&Publication>) -> Self {
        let installed = installed.as_ref().map_or(Self::Unserved, |control| Self::of(control, state));
        if installed == Self::Serving {
            return installed;
        }
        let now_ns = state.clock_ns;
        release.and_then(|release| Some((release, release.snapshot.as_deref()?)))
            .filter(|(release, snapshot)| {
                state.control.as_deref().is_none_or(|control| control != *snapshot)
                    && state.check_control_publication_order(snapshot, now_ns).is_ok()
                    && state.check_control_applicability(&release.model, snapshot, now_ns).is_ok()
            })
            .map_or(installed, |(_, snapshot)| Self::of(snapshot, state))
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
    /// which none was needed, and the event-thread time of judging.
    pub judged_cuts: u64,
    pub passes_not_needed: u64,
    pub judge_total_ns: u64,
    pub judge_maximum_ns: u64,
    /// Passes started, by what made them due: `first`, a changed input by
    /// its name, `unreleased_model`, `renewal`, `unserved`, `awaited_input`.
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
        /// Wall and CPU time of the pass on the learning thread, and whether
        /// it was stopped for a resource or abandoned.
        measured: background::Measured,
        /// Whether the pass ran policy improvement of the reference.
        improved_reference: bool,
        /// Whether the pass evaluated the published policy at its cut.
        evaluated_reference: bool,
        /// `ControlSolver::touch_shifts_evaluated` after the pass.
        touch_evaluated: Option<u64>,
        /// `ControlSolver::unreleased_model` after the pass.
        unreleased_model: Option<String>,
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
            Job::Solve(generation, job) => {
                let mut unit = background::Unit::begin(Kind::ControlSolve);
                let improvements = background::units(Kind::FullReference);
                let evaluations = background::units(Kind::FixedReference);
                let SolveJob { mut statistics, incumbent, official_mark, memory_continuity_interrupted } = *job;
                let publication = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| solver.solve(
                    &config, &mut statistics, incumbent.as_ref(), &official_mark,
                    memory_continuity_interrupted, &status_path,
                ))).unwrap_or_else(|_| {
                    solver = ControlSolver::default();
                    unit.abandon();
                    Err("control solve panicked".into())
                });
                let measured = unit.end();
                Outcome::Solved {
                    awaits: publication.as_ref().ok().and(solver.awaits()),
                    publication,
                    refusal: statistics.last_refusal().map(str::to_owned),
                    measured,
                    improved_reference: background::units(Kind::FullReference) != improvements,
                    evaluated_reference: background::units(Kind::FixedReference) != evaluations,
                    touch_evaluated: solver.touch_shifts_evaluated(),
                    unreleased_model: solver.unreleased_model().map(str::to_owned),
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
                    let _unit = background::Unit::begin(Kind::LearningStatus);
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
    /// Host capacity, background CPU, deferrals and their causes. The wall
    /// and CPU time of the control solve are `kinds.control_solve` there.
    pub background: BackgroundStatus,
    /// When the control solver ran, and what served the fast path meanwhile.
    pub reference: ReferenceStatus,
}

/// The control solve requests the host has not started, and what the next
/// one is admitted against. A request is a cut at which a pass is due (an
/// input changed, or the reference needs its successor) and cannot start
/// yet: a newer such cut replaces an unstarted one (the statistics behind it
/// are observed either way), so at most one is ever pending.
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
                    "; needs {} ms of CPU inside a solve budget of {} ms", need.cpu_ns / 1_000_000, need.budget_ns / 1_000_000,
                ));
                self.note = Some(format!(
                    "background control solve deferred: {} ({}{need}); the published reference serves until its own validity ends",
                    cause.name(), background::describe(),
                ));
            }
            self.deferred_by.push(cause);
        }
    }

    /// The pending request is no longer due: the reference in force serves
    /// again (a release was installed, or the facts returned to its domain)
    /// and no input changed.
    fn lapse(&mut self) {
        if self.pending.take().is_none() {
            return;
        }
        background::note_admitted(Kind::ControlSolve);
        if !self.deferred_by.is_empty() {
            let causes = std::mem::take(&mut self.deferred_by).into_iter().map(Shortage::name).collect::<Vec<_>>();
            self.note = Some(format!(
                "background control solve deferred by {} is no longer due: the reference in force serves",
                causes.join(", "),
            ));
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
    /// The running or last pass. The next one starts when an input changed
    /// since its start, or when the reference in force needs a successor
    /// (renewal due, or it does not apply) and the cut has advanced.
    solved: Option<Solved>,
    /// What the last pass waits for: while it holds, a later cut is no
    /// reason for another pass; a changed input or reference is.
    awaiting: Option<Awaits>,
    /// `ControlSolver::touch_shifts_evaluated` after the last pass.
    touch_evaluated: Option<u64>,
    /// `ControlSolver::unreleased_model` after the last pass, and the one a
    /// pass has already been started for.
    unreleased_model: Option<String>,
    unreleased_model_tried: Option<String>,
    /// Whether the running pass was started as a renewal.
    renewing: bool,
    /// The last cut at which the need for a pass was judged.
    judged: Option<u64>,
    /// The installed control last seen (active publication cut and end).
    watched_control: Option<(u64, u64)>,
    /// Notes for the run log, oldest first.
    notes: VecDeque<String>,
    /// After an observation failure: the statistics checkpoint was asked
    /// for, and what came back until the statistics are formed again.
    reload_requested: bool,
    reloaded: Option<Result<Saved>>,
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
            solved: None,
            awaiting: None,
            touch_evaluated: None,
            unreleased_model: None,
            unreleased_model_tried: None,
            renewing: false,
            judged: None,
            watched_control: None,
            notes: VecDeque::new(),
            reload_requested: false,
            reloaded: None,
            status_written: None,
            latest: None,
            requests: SolveRequests::default(),
            background_sample: None,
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

    /// A deferral of the control solve that began or ended, or a change in
    /// what the fast path is served by, for the run log.
    pub(crate) fn take_background_note(&mut self) -> Option<String> {
        self.requests.note.take().or_else(|| self.notes.pop_front()).or_else(background::take_note)
    }

    /// The statistics at a Core checkpoint cut, for its checkpoint thread.
    pub(crate) fn checkpoint(&self, cut: (u64, [u8; 32])) -> Result<Option<LearningCheckpoint>> {
        self.lock().checkpoint(cut.0, cut.1)
    }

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
            .map(|control| (control.active_published_at_ns(), control.active_valid_until_ns()));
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
        let mut solved_now = false;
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
                Ok(Outcome::Solved {
                    publication, refusal, awaits, measured, improved_reference, evaluated_reference,
                    touch_evaluated, unreleased_model, reconciliation,
                }) => {
                    self.solving = false;
                    solved_now = true;
                    self.status.solves += 1;
                    self.status.solve_awaits = awaits.map(|awaits| format!("{awaits:?}"));
                    self.awaiting = awaits.filter(|_| self.solved.is_some());
                    // The pass consumed the touch laws' step it was started
                    // on if its model now stands on a later count; a model it
                    // could not rebuild leaves the step as it was judged.
                    if self.touch_evaluated != touch_evaluated && let Some(last) = &mut self.solved {
                        last.dependencies.touch_due = None;
                    }
                    self.touch_evaluated = touch_evaluated;
                    self.unreleased_model = unreleased_model;
                    if std::mem::take(&mut self.renewing) {
                        let wall_ns = u64::try_from(measured.wall.as_nanos()).unwrap_or(u64::MAX);
                        self.status.reference.last_renewal_pass_ns = Some(wall_ns);
                        self.status.reference.maximum_renewal_pass_ns =
                            self.status.reference.maximum_renewal_pass_ns.max(wall_ns);
                    }
                    // What a useful pass needs is measured by one that ran
                    // to its end and evaluated the published policy. A pass
                    // that found the reference in force serving built
                    // nothing, and one stopped for a resource or abandoned
                    // only bounds the need from below.
                    if measured.stopped.is_none() && !improved_reference && evaluated_reference
                        && measured.cpu_ns.is_some()
                    {
                        self.requests.pass_cpu_ns = measured.cpu_ns;
                    }
                    // Statistics formed again since that solve began are not
                    // the ones it reconciled: their own first solve does.
                    let reconciliation = reconciliation
                        .filter(|(generation, _)| *generation == self.generation)
                        .map(|(_, reconciliation)| reconciliation);
                    let reconciled = {
                        let mut learning = self.lock();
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
                            self.solved = None;
                            self.awaiting = None;
                            self.touch_evaluated = None;
                            self.unreleased_model = None;
                            self.unreleased_model_tried = None;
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
        if learning.failure.is_none() && confirmed
            && let Some(cut) = learning.control.observed()
            && head == (cut.0 + 1, cut.1)
            // Judged once per cut, and again when a pass returned or a
            // request waits for admission.
            && (self.judged != Some(cut.0) || solved_now || self.requests.pending.is_some())
        {
            let judging = Instant::now();
            self.judged = Some(cut.0);
            let now_ns = state.clock_ns;
            let dependencies = Dependencies::at(&state, &learning, policy.minimum_records, self.touch_evaluated);
            let installed = state.applicable_installed_control(now_ns);
            let reference = Reference::at(&state, &installed, self.latest.as_deref());
            Self::watch(
                &mut self.status.reference, &mut self.watched_control, &mut self.notes, self.solving,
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
                Some(last) => last.dependencies.changed(&dependencies)
                    .or_else(|| (awaiting && last.reference != reference).then_some("awaited_input"))
                    .or_else(|| (!awaiting && self.unreleased_model.is_some()
                        && self.unreleased_model != self.unreleased_model_tried).then_some("unreleased_model"))
                    .or_else(|| (!awaiting && last.cut != cut).then(|| match reference {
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
                // A pass renews or replaces a reference that still applies only
                // if it can return before the solver's own deadline: the CPU
                // the last completed pass without policy improvement took, at
                // the rate the host delivers now, against the solver's budget
                // for the window of the installed control (the window the
                // solver publishes with, and the same budget function its
                // deadline is set from). With no applicable reference there
                // is nothing to keep using, and the pass is judged on the
                // host's shortages alone. A pass that must improve the
                // reference (its renewal, or none applies) is not started
                // while the last improvement was stopped for want of CPU and
                // the host delivers no more than it obtained then: it would
                // be stopped again and leave nothing.
                let need = installed.as_ref().ok().zip(self.requests.pass_cpu_ns).map(|(control, cpu_ns)| Need {
                    cpu_ns,
                    budget_ns: u64::try_from(mm_core::control::inventory::ResourceLimitedWork::budget(
                        control.published_at_ns, control.valid_until_ns,
                    ).as_nanos()).unwrap_or(u64::MAX),
                });
                if let Some(cause) = background::shortage(need).or_else(|| {
                    matches!(trigger, "renewal" | "unserved")
                        .then(|| background::stopped_shortage(Kind::FullReference)).flatten()
                }) {
                    // Nothing is copied or queued: the statistics keep observing
                    // and the next turn judges the then newest cut. The
                    // reference in force serves until its own validity ends.
                    self.requests.defer(cut.0, cause, need);
                } else {
                    self.requests.start(need);
                    *self.status.reference.passes_started.entry(trigger.to_owned()).or_default() += 1;
                    self.renewing = trigger == "renewal";
                    if self.renewing && let Ok(control) = &installed {
                        let lead_ns = control.active_valid_until_ns().saturating_sub(now_ns);
                        let reported = &mut self.status.reference;
                        reported.renewals_started += 1;
                        reported.last_renewal_lead_ns = Some(lead_ns);
                        reported.minimum_renewal_lead_ns =
                            Some(reported.minimum_renewal_lead_ns.map_or(lead_ns, |least| least.min(lead_ns)));
                        if reported.last_renewal_pass_ns.is_some_and(|pass_ns| pass_ns >= lead_ns) {
                            self.notes.push_back(format!(
                                "control renewal started with {} ms of the reference in force left; the last renewal pass \
                                 took {} ms: the reference serves to its own end and is not extended",
                                lead_ns / 1_000_000, reported.last_renewal_pass_ns.unwrap_or(0) / 1_000_000,
                            ));
                        }
                    }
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
                    self.solved = Some(Solved { cut, dependencies, reference });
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
            reported.solve_budget_ns = self.requests.admitted_on.map(|need| need.budget_ns);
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
