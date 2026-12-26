//! The Trader's model lifecycle (final design §6.2): install the model
//! and the control snapshot the in-process learning host releases, retire a
//! faulted epoch after its obligations settle, re-form the market memory
//! when coverage returns, and report the phase. The Trader evaluates
//! actions against the installed local continuation bound.
pub mod learner;
pub mod public_learner;
pub(crate) mod background;
pub(crate) mod placement;
mod status_io;
pub(crate) use status_io::LimitedWriter;

pub(crate) mod host;

pub(crate) mod resource_pressure;

use crate::{
    Result,
    execution::Binding,
    learning_window::Assembler,
    session::{LearningReceipt, Session},
};
use mm_core::engine::{Engine, Event, State};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoreWatermark {
    pub sequence: u64,
    pub chain_hash: String,
}

/// Protection while the model cannot decide.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRecovery {
    /// Lifetime of cancel intents prepared while the model cannot decide (ns).
    pub cancel_ttl_ns: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<ModelRecovery>,
}
impl Policy {
    pub fn validate(&self) -> Result<()> {
        if self.recovery.as_ref().is_some_and(|r| r.cancel_ttl_ns == 0) {
            return Err("model recovery cancel lifetime must be positive".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// No model installed and no publication yet.
    Bootstrapping,
    /// A model is published or installed; its market memory is warming or
    /// no control snapshot binds it yet.
    Warming,
    /// Market state is covered and current local continuation is installed.
    Active,
    /// The installed model cannot decide (coverage lost or a fault latched).
    Degraded,
    /// The epoch was retired; a new publication is awaited.
    Recovering,
}

/// Captured from the model at the actual cut. A new execution/control
/// publication need not change the parameter identity or either evidence cut.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HawkesRevision {
    pub adaptive_updates: u64,
    pub ladder_levels: usize,
    pub model_sha256: String,
    pub parameters_sha256: String,
    pub trained_through: u64,
    pub scored_through: Option<u64>,
}

impl HawkesRevision {
    fn of(model: &mm_core::control::model::Model, sha: &str) -> Self {
        let law = &model.market;
        Self {
            model_sha256: sha.to_owned(),
            adaptive_updates: law.adaptive_updates,
            ladder_levels: law.parameters.channels.len() / 6,
            parameters_sha256: law.parameters_sha256.clone(),
            trained_through: law.trained_through.sequence,
            scored_through: law.qualification.as_ref().map(|q| q.scored_through.sequence),
        }
    }

    pub(crate) fn installed(state: &State) -> Option<Self> {
        Some(Self::of(state.model.as_deref()?, &state.market.as_ref()?.model_sha256))
    }
}

/// What the operator reads (`model_lifecycle.json`, run log).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub phase: Phase,
    pub epoch: u64,
    pub model_sha256: Option<String>,
    pub control_sha256: Option<String>,
    pub control_published_ns: Option<u64>,
    pub control_valid_until_ns: Option<u64>,
    pub continuation_evidence_sha256: Option<String>,
    pub published_model_sha256: Option<String>,
    #[serde(default)]
    pub published_hawkes: Option<HawkesRevision>,
    #[serde(default)]
    pub installed_hawkes: Option<HawkesRevision>,
    #[serde(default)]
    pub hawkes_parameter_installs: u64,
    pub published_control_sha256: Option<String>,
    pub installs: u64,
    pub control_installs: u64,
    pub last_control_cut_to_install_ns: Option<u64>,
    pub operating_continuation_samples: u64,
    pub applicable_continuation_samples: u64,
    pub retired_epochs: u64,
    /// The last model epoch retirement (#408): why (a model fault, market
    /// history resumed after an outage — a gap in the prints makes the model
    /// retire and learn again — or a newer publication), when, and when the
    /// lifecycle was next Active (decisions possible again). Each
    /// retirement and each recovery is also a run log `model_lifecycle`
    /// record (`retired_ns`; `retirement_recovery_ns`).
    pub last_retirement: Option<Retirement>,
    pub market_recoveries: u64,
    pub refusal: Option<String>,
    pub retained_prints: usize,
    pub oldest_print_age_ns: Option<u64>,
    pub appended_cuts: usize,
    pub oldest_appended_cut: Option<u64>,
    pub publication_lag_records: Option<u64>,
    pub installation_cut_refusals: u64,
    pub installation_history_refusals: u64,
    /// Event-thread time of the lifecycle's own steps (#408 后台发布耗时,
    /// the foreground share): reading the learning host's report, installing
    /// or switching to a publication (journaling it included), and re-forming
    /// the market memory. Last and largest since start, in ns. The solve
    /// itself runs on the learning thread (`learning.background`).
    pub timings: Timings,
    /// Evaluations where materializing every visited term would exceed memory.
    pub queue_filter_states_binding: u64,
    /// CPU ns per queue filter entry the budget in force divides by (the
    /// probe's batch mean); None before a probe measured it.
    pub queue_filter_ns_per_entry: Option<f64>,
    /// Mean residual throughput and non-filter P99 are measured on
    /// the same records. The smaller of throughput room and ceiling
    /// minus P99 governs the expansion, with no work at zero room.
    pub queue_filter_throughput_room_ns: Option<u64>,
    pub queue_filter_transport_cpu_p99_ns: Option<u64>,
    pub queue_filter_other_cpu_p99_ns: Option<u64>,
    pub queue_filter_other_apply_p99_ns: Option<u64>,
    pub queue_filter_share_ns: Option<u64>,
    /// Events whose queue filter budget refused an order's expansion
    /// (`ExecutionBelief::filter_refusals`): every one since this process
    /// started, counted per order as it rose at the Learner's budget
    /// evaluations (orders that left included); and how many of the orders
    /// the Core tracks now had any.
    pub queue_filter_refusals: u64,
    pub queue_filter_refusing_orders: u64,
    /// Filter evaluations of orders since this process started (the same
    /// accounting), and refusals per evaluation: the FIFO resource refusal
    /// rate the closeout §9 decision reads. None before any evaluation.
    pub queue_filter_evaluations: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub queue_filter_refusal_rate: Option<f64>,
    pub learning: Option<host::LearningStatus>,
}

/// One model epoch retirement and its recovery (`Status::last_retirement`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Retirement {
    pub reason: String,
    pub retired_ns: u64,
    /// The first Active phase after it; None while recovering.
    pub active_again_ns: Option<u64>,
}

/// Last and largest event-thread time of each lifecycle step, ns.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Timings {
    #[serde(default)]
    pub host_total_ns: u64,
    #[serde(default)]
    pub consume_total_ns: u64,
    #[serde(default)]
    pub finish_total_ns: u64,
    #[serde(default)]
    pub consume_calls: u64,
    pub host_tick_last_ns: u64,
    pub host_tick_maximum_ns: u64,
    pub consume_last_ns: Option<u64>,
    pub consume_maximum_ns: u64,
    pub market_recovery_last_ns: Option<u64>,
    pub market_recovery_maximum_ns: u64,
    /// Journal encoding of the last and the largest control snapshot
    /// installed (bytes): what each model/control switch adds to the Core
    /// WAL besides the model record.
    pub control_encoded_last_bytes: Option<u64>,
    pub control_encoded_maximum_bytes: u64,
}

/// The run log values of one installation (#408 measurement list, control
/// renewal): its event-thread time and, with a control snapshot, its journal
/// size, the age of its cut and the cover it has left. One record per
/// installed control, so every renewal of a window is listed.
fn control_install_values(
    install_ns: u64,
    commit: &mm_core::engine::WalCommit,
    control: Option<&mm_core::engine::Encoded<mm_core::control::snapshot::ControlSnapshot>>,
    now_ns: u64,
) -> Vec<(&'static str, i128)> {
    // The WAL record this installation appended: its sequence and bytes.
    let mut values = vec![
        ("install_ns", i128::from(install_ns)),
        ("wal_sequence", i128::from(commit.sequence)),
        ("wal_bytes", i128::from(commit.wal_bytes)),
    ];
    if let Some(encoded) = control {
        let snapshot = encoded.value();
        values.push(("control_encoded_bytes", encoded.json().len() as i128));
        values.push(("control_cut_age_ns", i128::from(now_ns.saturating_sub(snapshot.published_at_ns))));
        values.push(("control_cover_left_ns", i128::from(snapshot.valid_until_ns.saturating_sub(now_ns))));
    }
    values
}

/// Elapsed time since `started` in ns, saturated.
fn elapsed_ns(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// One lifecycle transition, for the run log.
pub struct Note {
    pub phase: Phase,
    pub detail: String,
    pub model_sha256: Option<String>,
    /// Integer readings of the transition, written as run log values (the
    /// detail text is redacted and short): one record per control
    /// installation carries its size, the age of its cut and its cover left.
    pub values: Vec<(&'static str, i128)>,
}

pub struct Lifecycle {
    policy: Policy,
    status: Status,
    writer: StatusWriter,
    contract_sha256: String,
    adapter_binding: String,
    learning: Option<host::Host>,
    observed_ns: u64,
    draining_cut: Option<u64>,
    /// The installed control snapshot `status.release_solve` was read from.
    /// The control solve totals last recorded in the run log (completed and
    /// stopped units, their wall and CPU time): each newer pass is recorded
    /// once, by the difference.
    solves_recorded: Option<(u64, u64, u64, u64)>,
    /// The journal encoding of the control snapshot in force, kept from
    /// its installation or being made on a thread of its own
    /// (`installed_control_encoded`).
    control_encoding: Option<ControlEncoding>,
}
/// The encoding of one installed control snapshot: ready, or still being
/// made off the event thread.
enum ControlEncoding {
    Ready(mm_core::engine::Encoded<mm_core::control::snapshot::ControlSnapshot>),
    Pending(
        Arc<mm_core::control::snapshot::ControlSnapshot>,
        std::sync::mpsc::Receiver<Result<mm_core::engine::Encoded<mm_core::control::snapshot::ControlSnapshot>>>,
    ),
}

/// `model_lifecycle.json` next to `status.json`, rewritten on change.
/// Counters and ages move on every Trader turn; rewriting the file each
/// turn (about 125 renames a second on Tokyo) contended with the Core WAL
/// fsyncs. A change of phase, epoch or identity is written at once, any
/// other change at most once per `STATUS_INTERVAL`.
///
/// The event thread only compares the status with the last one handed over
/// (structural equality, no encoding) and, when one is due, moves a copy
/// into a one-slot mailbox. The JSON encoding, the temporary file and the
/// rename run on the `lifecycle-status` thread: they used to encode the
/// whole status on every turn of the single writer.
struct StatusWriter {
    slot: Arc<Mutex<Option<Status>>>,
    wake: std::sync::mpsc::SyncSender<()>,
    last: Option<Status>,
    handed: Option<std::time::Instant>,
}
const STATUS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// Whether two statuses differ in what is written at once.
fn same_identity(a: &Status, b: &Status) -> bool {
    a.phase == b.phase
        && a.epoch == b.epoch
        && a.model_sha256 == b.model_sha256
        && a.control_sha256 == b.control_sha256
        && a.published_model_sha256 == b.published_model_sha256
        && a.published_control_sha256 == b.published_control_sha256
        && a.refusal == b.refusal
}
impl StatusWriter {
    fn open(state_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(state_dir).map_err(|e| format!("{}: {e}", state_dir.display()))?;
        let path = state_dir.join("model_lifecycle.json");
        let slot: Arc<Mutex<Option<Status>>> = Arc::default();
        let (wake, woken) = std::sync::mpsc::sync_channel::<()>(1);
        let pending = Arc::clone(&slot);
        // Ends when the lifecycle (and with it `wake`) is dropped.
        std::thread::Builder::new()
            .name("lifecycle-status".into())
            .spawn(move || {
                lower_priority();
                while woken.recv().is_ok() {
                    let latest = pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
                    let Some(status) = latest else { continue };
                    let _unit = background::Unit::begin(background::Kind::LifecycleStatus);
                    let Ok(text) = serde_json::to_string(&status) else { continue };
                    // Operator status only: a failed write leaves the older file.
                    let tmp = path.with_extension("json.partial");
                    if std::fs::write(&tmp, &text).is_ok() {
                        let _ = std::fs::rename(&tmp, &path);
                    }
                }
            })
            .map_err(|e| format!("lifecycle status thread: {e}"))?;
        Ok(Self { slot, wake, last: None, handed: None })
    }
    fn publish(&mut self, status: &Status) {
        let due = match &self.last {
            None => true,
            Some(last) if !same_identity(last, status) => true,
            Some(last) => {
                self.handed.is_none_or(|at| at.elapsed() >= STATUS_INTERVAL) && last != status
            }
        };
        if !due {
            return;
        }
        let previous = self.slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(status.clone());
        // One wake-up per pending status: a slot already full has one queued.
        if previous.is_none() {
            let _ = self.wake.try_send(());
        }
        self.last = Some(status.clone());
        self.handed = Some(std::time::Instant::now());
    }
}

fn sync_directory(directory: &Path) -> Result<()> {
    std::fs::File::open(directory)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| format!("{}: {e}", directory.display()))
}

pub(crate) fn lower_priority() {
    placement::leave_event_core();
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }
}

impl Lifecycle {
    /// `learning`: the in-process learning host, attached to the engine
    /// before any record of this run was applied.
    pub(crate) fn start(policy: Policy, binding: &Binding, state_dir: &Path, learning: Option<host::Host>) -> Result<Self> {
        policy.validate()?;
        Ok(Self {
            policy,
            status: Status {
                phase: Phase::Bootstrapping,
                epoch: 0,
                model_sha256: None,
                control_sha256: None,
                control_published_ns: None,
                control_valid_until_ns: None,
                continuation_evidence_sha256: None,
                published_model_sha256: None,
                published_hawkes: None,
                installed_hawkes: None,
                hawkes_parameter_installs: 0,
                published_control_sha256: None,
                installs: 0,
                control_installs: 0,
                last_control_cut_to_install_ns: None,
                operating_continuation_samples: 0,
                applicable_continuation_samples: 0,
                retired_epochs: 0,
                last_retirement: None,
                market_recoveries: 0,
                refusal: None,
                retained_prints: 0,
                oldest_print_age_ns: None,
                appended_cuts: 0,
                oldest_appended_cut: None,
                publication_lag_records: None,
                installation_cut_refusals: 0,
                installation_history_refusals: 0,
                timings: Timings::default(),
                queue_filter_states_binding: 0,
                queue_filter_ns_per_entry: None,
                queue_filter_throughput_room_ns: None,
                queue_filter_other_apply_p99_ns: None,
                queue_filter_transport_cpu_p99_ns: None,
                queue_filter_other_cpu_p99_ns: None,
                queue_filter_share_ns: None,
                queue_filter_refusals: 0,
                queue_filter_refusing_orders: 0,
                queue_filter_evaluations: 0,
                queue_filter_refusal_rate: None,

                learning: learning.as_ref().map(|host| host.status().clone()),
            },
            writer: StatusWriter::open(state_dir)?,
            contract_sha256: mm_core::joint::controller::fingerprint(&binding.contract)?,
            adapter_binding: binding.adapter_fingerprint()?,
            learning,
            observed_ns: 0,
            draining_cut: None,
            solves_recorded: None,
            control_encoding: None,
        })
    }
    fn phase(&self, state: &State, now_ns: u64) -> Phase {
        if state.model.is_none() {
            return if self.status.retired_epochs > 0 || state.model_epoch > 0 {
                Phase::Recovering
            } else if self.status.published_model_sha256.is_some() {
                Phase::Warming
            } else {
                Phase::Bootstrapping
            };
        }
        if state.model_fault.is_some() || state.model_unavailable.is_some() {
            return Phase::Degraded;
        }
        let covered = state
            .market
            .as_ref()
            .is_some_and(|market| market.degraded.is_none());
        if covered && Self::memory_readiness(state, now_ns).is_ok()
            && state.model_cuts_verified() && state.control_cuts_verified()
            && Self::covers_obligations(state, now_ns)
        {
            Phase::Active
        } else {
            Phase::Warming
        }
    }
    // Funding and time validity alone do not prove that the current
    // portfolio still fits the release after a private fill or amendment.
    fn covers_obligations(state: &State, now_ns: u64) -> bool {
        state.serving_installed_control(now_ns).is_ok()
    }

    fn memory_readiness(state: &State, now_ns: u64) -> Result<()> {
        let model = state.model.as_ref().ok_or("no installed model")?;
        model.market.prehistory_cut_at(state.model_since_ns, now_ns)?;
        Ok(())
    }
    /// Whether the installed epoch needs retirement before learning can resume.
    fn unrecoverable(state: &State) -> Option<String> {
        state.model.as_ref()?;
        if let Some(reason) = &state.model_fault {
            return Some(format!("model fault: {reason}"));
        }
        // A resumed transport can establish a new history origin only after
        // retiring the posterior that spans its hole. Reconstruction states
        // remain gaps until the snapshot and its native bridge complete.
        let reason = state.model_unavailable.as_ref()?;
        let mut resumed = false;
        for source in state.public_sources.values() {
            let rebasable = source.can_rebase_origin();
            resumed |= rebasable;
            if source.identified_gap() && !rebasable {
                return None;
            }
        }
        resumed.then(|| format!("market history resumed after an outage: {reason}"))
    }
    /// Coverage is back after an outage: the book is healthy, the mark is
    /// fresh, no public source has an identified gap.
    fn coverage_returned(state: &State, now_ns: u64) -> bool {
        state.model_unavailable.is_some()
            && state.model_fault.is_none()
            && state.current_depth_until_ns(now_ns).is_some()
            && !state.public_sources.values().any(mm_core::input::PublicCursor::identified_gap)
            && state.current_mark_until_ns(now_ns).is_some()
    }
    /// One turn of the lifecycle on the single writer, at a quiet point of
    /// the loop. Every state change is a journaled Core event; a refused one
    /// leaves the kernel as it was and is reported.
    pub fn tick(&mut self, engine: &mut Engine, session: &mut Session, now_ns: u64) -> Result<Vec<Note>> {
        let mut notes = Vec::new();
        let now_ns = now_ns.max(engine.state().clock_ns);
        // An irrecoverable posterior ends the epoch once obligations settle.
        if let Some(reason) = Self::unrecoverable(engine.state()) {
            match engine
                .state()
                .check_model_retirement(now_ns)
                .and_then(|_| engine.retire_model(&reason, now_ns))
            {
                Ok(_) => {
                    session.clear_model();
                    self.status.retired_epochs += 1;
                    self.status.model_sha256 = None;
                    notes.push(Note {
                        phase: Phase::Recovering,
                        detail: format!("model epoch retired: {reason}"),
                        model_sha256: None,
                        values: vec![("retired_ns", i128::from(now_ns))],
                    });
                    self.status.last_retirement = Some(Retirement { reason, retired_ns: now_ns, active_again_ns: None });
                }
                Err(refused) => {
                    self.status.refusal = Some(format!("{reason}; epoch retirement refused: {refused}"));
                }
            }
        }
        // Coverage returned: re-form the memory from rest.
        if let Some(model) = engine.state().model.clone()
            && Self::coverage_returned(engine.state(), now_ns)
        {
            let recover_started = std::time::Instant::now();
            let recovered = engine.recover_market(now_ns);
            let recovery_ns = elapsed_ns(recover_started);
            self.status.timings.market_recovery_last_ns = Some(recovery_ns);
            self.status.timings.market_recovery_maximum_ns = self.status.timings.market_recovery_maximum_ns.max(recovery_ns);
            match recovered {
                Ok(_) => {
                    self.status.market_recoveries += 1;
                    notes.push(Note {
                        phase: Phase::Warming,
                        detail: format!("market coverage returned: memory re-formed from rest in {recovery_ns} ns"),
                        model_sha256: Some(model.sha256()?),
                        values: Vec::new(),
                    });
                }
                Err(refused) => self.status.refusal = Some(format!("market recovery refused: {refused}")),
            }
        }
        if engine.state().model.is_none()
            && engine.state().public_sources.values().any(mm_core::input::PublicCursor::can_rebase_origin)
        {
            engine.apply(Event::PublicHistoryOrigin { now_ns })?;
        }
        // Core can clear a publication independently (e.g. a rules change).
        // Invalidate the cached identity before comparing the next release.
        if engine.state().control.is_none() {
            self.status.control_sha256 = None;
            self.control_encoding = None;
        }
        // The learning host's release.
        let release = match self.learning.as_mut() {
            Some(learning) => {
                let host_started = std::time::Instant::now();
                let release = learning.tick(engine);
                let tick_ns = elapsed_ns(host_started);
                self.status.timings.host_total_ns = self.status.timings.host_total_ns.saturating_add(tick_ns);
                self.status.timings.host_tick_last_ns = tick_ns;
                self.status.timings.host_tick_maximum_ns = self.status.timings.host_tick_maximum_ns.max(tick_ns);
                self.status.learning = Some(learning.status().clone());
                // One run log record per background control solve that
                // ended since the last one (#408 measurement list, control
                // renewal): its wall and CPU time. The totals are cumulative,
                // so a pass seen a sample late is still counted once.
                let solve = learning.status().background.kinds.control_solve;
                let totals = (solve.units, solve.stopped_units, solve.wall_ns, solve.cpu_ns);
                match self.solves_recorded {
                    Some(seen) if (totals.0, totals.1) != (seen.0, seen.1) => {
                        notes.push(Note {
                            phase: self.status.phase,
                            detail: "background control solve ended".into(),
                            model_sha256: None,
                            values: vec![
                                ("solves_completed", i128::from(totals.0.saturating_sub(seen.0))),
                                ("solves_stopped", i128::from(totals.1.saturating_sub(seen.1))),
                                ("solve_wall_ns", i128::from(totals.2.saturating_sub(seen.2))),
                                ("solve_cpu_ns", i128::from(totals.3.saturating_sub(seen.3))),
                            ],
                        });
                        self.solves_recorded = Some(totals);
                    }
                    Some(_) => {}
                    None => self.solves_recorded = Some(totals),
                }
                // Changes in what background work waits for and in what the
                // fast path is served by, for the run log.
                for detail in learning.take_background_notes() {
                    notes.push(Note { phase: self.status.phase, detail, model_sha256: None, values: Vec::new() });
                }
                // Statistics that stopped, were formed again or could not be
                // are a transition the run log records, not only a status line.
                if let Some(detail) = learning.take_alarm() {
                    notes.push(Note {
                        phase: self.status.phase,
                        detail: format!("learning: {detail}"),
                        model_sha256: self.status.model_sha256.clone(),
                        values: Vec::new(),
                    });
                }
                // Without its observation thread nothing is learned,
                // published or solved again in this process: the service
                // stops with that reason rather than quote until the
                // installed control runs out.
                if learning.stopped() {
                    return Err("learning observation thread stopped".into());
                }
                release
            }
            None => Ok(None),
        };
        match release {
            Ok(Some(publication)) => {
                if self.status.published_model_sha256.as_ref() != Some(&publication.model_sha256) {
                    self.status.published_hawkes = Some(HawkesRevision::of(&publication.model, &publication.model_sha256));
                    self.status.published_model_sha256 = Some(publication.model_sha256.clone());
                }
                self.status.published_control_sha256 = publication.snapshot_sha256.clone();
                let consume_started = std::time::Instant::now();
                let consumed = self.consume(engine, session, &publication, now_ns, &mut notes);
                let consume_ns = elapsed_ns(consume_started);
                let t = &mut self.status.timings;
                t.consume_total_ns = t.consume_total_ns.saturating_add(consume_ns);
                t.consume_calls = t.consume_calls.saturating_add(1);
                t.consume_last_ns = Some(consume_ns);
                self.status.timings.consume_maximum_ns = self.status.timings.consume_maximum_ns.max(consume_ns);
                consumed?;
            }
            Ok(None) => {}
            Err(reason) => self.status.refusal = Some(format!("learning: {reason}")),
        }
        let now_ns = now_ns.max(engine.state().clock_ns);
        let finish = std::time::Instant::now();
        self.finish(engine.state(), now_ns, &mut notes);
        self.status.timings.finish_total_ns = self.status.timings.finish_total_ns.saturating_add(elapsed_ns(finish));
        if now_ns.saturating_sub(self.observed_ns) >= 1_000_000_000 {
            self.observed_ns = now_ns;
            let state = engine.state();
            let mandate = &state.config.mandate;
            if mandate.operating.is_some()
                && state.operating_opening.as_ref().is_some_and(|opening| opening.completed_ns <= now_ns)
                && state.operating_ledger.closing.is_none()
            {
                self.status.operating_continuation_samples = self.status.operating_continuation_samples.saturating_add(1);
                if self.status.phase == Phase::Active {
                    self.status.applicable_continuation_samples = self.status.applicable_continuation_samples.saturating_add(1);
                }
            }
            let bridge = &state.public_prints;
            self.status.retained_prints = bridge.trades.len();
            self.status.oldest_print_age_ns = bridge.trades.front()
                .map(|(_, trade)| now_ns.saturating_sub(trade.receive_ns));
            (self.status.appended_cuts, self.status.oldest_appended_cut) = engine.installation_cut_coverage();
        }
        Ok(notes)
    }
    fn consume(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        publication: &learner::Publication,
        now_ns: u64,
        notes: &mut Vec<Note>,
    ) -> Result<()> {
        let learner::Publication {
            model: published_model,
            model_sha256,
            snapshot: published_control,
            snapshot_sha256,
            adapter_binding,
            ..
        } = publication;
        let model = &**published_model;
        let snapshot = published_control.as_ref().map(mm_core::engine::Encoded::value);
        if adapter_binding != &self.adapter_binding {
            self.status.refusal = Some("published model belongs to another deployment or environment".into());
            return Ok(());
        }
        if model.contract_sha256 != self.contract_sha256 {
            self.status.refusal = Some("published model belongs to another contract".into());
            return Ok(());
        }
        self.status.publication_lag_records = engine.committed_watermark().0
            .checked_sub(model.built_through.sequence);
        // An unchanged verified market-only publication has no install or
        // control withdrawal to authorize. Never skip a pending handoff.
        let state=engine.state();
        if self.draining_cut.is_none() && snapshot.is_none() && state.control.is_none()
            && state.market.as_ref().is_some_and(|m| &m.model_sha256==model_sha256)
            && state.model_cuts_verified() && state.model.is_some()
        {
            return Ok(());
        }
        let installed = state.market.as_ref().map(|market| market.model_sha256.clone());
        // Finish a ready decision while its actual certificate still binds.
        // Any resulting Prepare participates in the ordinary handoff barrier
        // below. The host retains only its latest publication.
        if installed.as_ref().is_some_and(|current| current != model_sha256
            || (snapshot_sha256.is_some() && *snapshot_sha256 != self.status.control_sha256))
        {
            session.drain_before_publication(engine, now_ns)?;
            // Coalesce compatible refreshes behind exactly one worker cut.
            // Never wait on its successor, extend its expiry or pin a fault.
            let state = engine.state();
            if let Some(cut) = session.applicable_job(now_ns)
                && !session.account_update_pending()
                && state.model_cuts_verified() && state.control_cuts_verified()
                && state.model.as_ref().is_some_and(|held| model.market.shares_memory_basis(&held.market))
                && Self::covers_obligations(state, now_ns)
                && *self.draining_cut.get_or_insert(cut) == cut
            {
                return Ok(());
            }
        }
        self.draining_cut = None;
        // Waiting commands can already carry a working-cut certificate.
        // Replacing its model before activation invalidates both legs. The
        // same applies to an economic Cancel until socket handoff. Never
        // extend the command deadline or delay emergency cancellation.
        if installed.is_some() && (engine.state().maker_write_in_flight()
            || engine.state().pending_commands().any(|(_, intent)| {
                use mm_core::engine::CommandStatus::{Waiting, Prepared, Attempted};
                intent.prepared_working_cut.is_some()
                    && intent.sent_ns.is_none() && now_ns < intent.expires_ns
                    && matches!(intent.status, Waiting | Prepared | Attempted)
            }))
        {
            self.status.refusal = Some("model switch waits for a model-bound write".into());
            return Ok(());
        }
        // A new basis carries its own reconstruction. Resolve the exact
        // durable WAL cut just as for cold installation, keeping the serving
        // model intact on any refusal. Core repeats the retirement checks.
        let replacing = engine.state().model.as_ref()
            .is_some_and(|held| !model.market.shares_memory_basis(&held.market));
        if replacing && (learner::pins_epoch(engine.state(), model.market.qualification.is_some())
            || engine.state().check_model_retirement(now_ns).is_err())
        {
            self.status.refusal = Some("new basis awaits settled execution, reconciliation or qualification".into());
            return Ok(());
        }
        // A basis change clears the installed control. Do not create an
        // avoidable gap while the old bundle still covers actual obligations.
        // Never extend validity or transfer a snapshot across model hashes.
        if replacing && engine.state().model_cuts_verified()
            && engine.state().control_cuts_verified()
            && Self::covers_obligations(engine.state(), now_ns)
            && !snapshot.as_ref().is_some_and(|s|
                s.model_sha256.as_str() == model_sha256.as_str() && s.covers(now_ns)
                && engine.state().check_continuation_obligations(&s.continuation, now_ns).is_ok())
        {
            self.status.refusal = Some("basis change awaits a matching control while current bundle serves".into());
            return Ok(());
        }
        match installed.filter(|_| !replacing) {
            None => {
                if engine.state().model_fault.is_some() {
                    return Ok(());
                }
                let Some(bound) = model.market.prehistory_cut.as_ref() else {
                    self.status.refusal = Some("market installation awaits initialization evidence".into());
                    return Ok(());
                };
                let through = model.market.memory_initialization.as_ref()
                    .map_or(&bound.through, |initialization| &initialization.through);
                self.status.publication_lag_records = engine.committed_watermark().0.checked_sub(through.sequence);
                // Core replays the authenticated suffix before committing the new memory.
                let Some(memory_cut) = mm_core::journal::parse_hex(&through.chain_sha256)
                    .and_then(|hash| engine.state_sequence_at(through.sequence, &hash))
                else {
                    self.status.installation_cut_refusals = self.status.installation_cut_refusals.saturating_add(1);
                    self.status.refusal = Some("market installation awaits evidence at a Core cut of this run".into());
                    return Ok(());
                };
                if !engine.state().public_prints.covers_since(memory_cut) {
                    self.status.installation_history_refusals = self.status.installation_history_refusals.saturating_add(1);
                    self.status.refusal = Some("market installation requires a newer cut inside the retained market suffix".into());
                    return Ok(());
                }
                let install_started = std::time::Instant::now();
                // A refused install is tried again each turn: the attempt
                // checks, and copies nothing of the model until accepted.
                match engine.install_model(published_model, now_ns, Some(memory_cut)) {
                    Ok(_) => {
                        let install_ns = elapsed_ns(install_started);
                        session.configure_model(&self.policy);
                        if replacing {
                            self.status.retired_epochs += 1;
                            self.status.control_sha256 = None;
                            self.control_encoding = None;
                        }
                        self.status.installs += 1;
                        self.status.model_sha256 = Some(model_sha256.clone());
                        self.status.refusal = None;
                        notes.push(Note {
                            phase: Phase::Warming,
                            detail: format!(
                                "model epoch {} installed from the Learner publication in {install_ns} ns",
                                engine.state().model_epoch
                            ),
                            model_sha256: Some(model_sha256.clone()),
                            values: Vec::new(),
                        });
                    }
                    Err(reason) => {
                        self.note_refusal(format!("model installation refused: {reason}"), notes);
                        return Ok(());
                    }
                }
            }
            Some(current) if &current != model_sha256 || !engine.state().model_cuts_verified() => {
                let installed = engine.state().model.as_deref().ok_or("market state lacks its installed model")?;
                if !model.covers_model_evidence(installed) {
                    self.status.refusal = Some("published model has stale evidence".into());
                    return Ok(());
                }
                let same_basis = model.market.shares_memory_basis(&installed.market);
                if same_basis {
                    let formed = engine.state().model_since_ns;
                    let covered = installed.market.prehistory_cut_at(formed, now_ns).is_ok();
                    if let Err(reason) = model.market.prehistory_cut_at(formed, now_ns) {
                        self.status.refusal = Some(format!("replacement awaits current formation: {reason}"));
                        return Ok(());
                    }
                    let installed_control = engine.state().applicable_installed_control(now_ns).ok();
                    let published_snapshot = snapshot.as_ref().filter(|snapshot| {
                        snapshot.model_sha256.as_str() == model_sha256.as_str()
                            && engine.state().check_control_publication_order(snapshot, now_ns).is_ok()
                            && if installed_control.is_some() {
                                engine.state().check_control_applicability(model, snapshot, now_ns).is_ok()
                            } else {
                                engine.state().check_control_memory(model, snapshot, now_ns).is_ok()
                            }
                    });
                    // A release that restates the installed economic law at a
                    // later evidence cut, with no control snapshot to attach,
                    // changes nothing a decision reads: switching would only
                    // journal the same law again. A changed market or
                    // execution parameter, a new memory basis or an attached
                    // snapshot still switches.
                    if published_snapshot.is_none()
                        && engine.state().model_cuts_verified()
                        && covered && model.same_economic_law(installed)
                        && (engine.state().control.is_none() || installed_control.is_some())
                    {
                        return Ok(());
                    }
                    // A model without its control never replaces a bundle whose
                    // control is still inside its validity: the switch would
                    // discard that control. One that only left its priced
                    // domain (Funding rate, funded inventory lattice) applies
                    // again when the facts return; until its validity ends
                    // the Learner renews it or releases the next bundle.
                    let installed_within_validity = engine.state().control.as_deref().is_some_and(|control| {
                        control.model_sha256.as_str() == current.as_str()
                            && control.covers(now_ns)
                    });
                    if published_snapshot.is_none()
                        && engine.state().model_cuts_verified()
                        && engine.state().control_cuts_verified()
                        && covered && installed_within_validity
                    {
                        self.status.refusal = Some(
                            "new model awaits a matching applicable control snapshot; retaining the current bundle".into(),
                        );
                        return Ok(());
                    }
                    // The published snapshot comes with its journal
                    // encoding. The installed one, kept under a re-verified
                    // model, has the encoding of its own installation; one
                    // restored from the journal is encoded on a thread of
                    // its own, and the switch waits for that.
                    let control = if published_snapshot.is_some() {
                        let sha = snapshot_sha256.clone().ok_or("published snapshot lacks an identity")?;
                        let encoded = published_control.clone().ok_or("published snapshot lacks its journal encoding")?;
                        Some((encoded, sha))
                    } else if &current == model_sha256 && installed_control.is_some() {
                        let installed = Arc::clone(engine.state().control.as_ref().ok_or("installed control missing")?);
                        let Some(encoded) = self.installed_control_encoded(&installed)? else {
                            self.status.refusal = Some("installed control snapshot is being encoded for the model switch".into());
                            return Ok(());
                        };
                        // The identity is the digest of the text just
                        // encoded: the snapshot is not serialized again
                        // here for it.
                        let sha = encoded.sha256();
                        Some((encoded, sha))
                    } else {
                        None
                    };
                    let switch_started = std::time::Instant::now();
                    let switched = engine.switch_model(
                        published_model, control.as_ref().map(|(encoded, _)| encoded), now_ns,
                    );
                    match switched {
                        Ok(commit) => {
                            let switch_ns = elapsed_ns(switch_started);
                            self.status.installs += 1;
                            self.status.control_installs += u64::from(control.is_some());
                            if let Some((encoded, _)) = &control {
                                if published_snapshot.is_some() && let Some(host) = &self.learning {
                                    host.note_publication_delivery(publication);
                                }
                                self.note_control_bytes(encoded);
                                self.status.last_control_cut_to_install_ns = now_ns.checked_sub(encoded.value().published_at_ns);
                            }
                            self.control_encoding = control.as_ref().map(|(encoded, _)| ControlEncoding::Ready(encoded.clone()));
                            self.status.model_sha256 = Some(model_sha256.clone());
                            self.status.control_sha256 = control.as_ref().map(|(_, sha)| sha.clone());
                            self.status.refusal = None;
                            notes.push(Note {
                                phase: self.phase(engine.state(), now_ns),
                                detail: format!(
                                    "model switched on the current market memory basis (control {})",
                                    control.is_some(),
                                ),
                                model_sha256: Some(model_sha256.clone()),
                                values: {
                                    let mut values = control_install_values(
                                        switch_ns, &commit, control.as_ref().map(|(encoded, _)| encoded), now_ns,
                                    );
                                    // Reuse the exact journal encoding. No serialization on the event thread.
                                    values.push(("model_encoded_bytes", published_model.json().len() as i128));
                                    values.push(("publication_encoding_ns", i128::from(publication.encoding_ns)));
                                    values.push(("publication_delivery_ns", i128::from(u64::try_from(switch_started.saturating_duration_since(publication.encoded_at).as_nanos()).unwrap_or(u64::MAX))));
                                    values
                                },
                            });
                        }
                        Err(reason) => self.note_refusal(format!("compatible model switch refused: {reason}"), notes),
                    }
                    return Ok(());
                }
                return Err("inconsistent market basis during model switch".into());
            }
            Some(current) => {
                if snapshot.is_none() && let Some(installed) = engine.state().control.as_ref() {
                    // A transient account refresh or Funding gap blocks use at
                    // the current cut. Withdrawing here would also permanently
                    // bar this verified cut after the missing facts return.
                    let state = engine.state();
                    if state.model_cuts_verified() && state.control_cuts_verified()
                        && state.model_fault.is_none() && state.model_unavailable.is_none()
                        && installed.model_sha256 == current && installed.covers(now_ns)
                    {
                        self.status.refusal = Some(
                            "publication has no replacement control snapshot; retaining the current bundle".into(),
                        );
                        return Ok(());
                    }
                    let snapshot_sha256 = installed.sha256()?;
                    match engine.apply(Event::WithdrawControl { snapshot_sha256, now_ns }) {
                        Ok(_) => {
                            self.status.control_sha256 = None;
                            self.control_encoding = None;
                            self.status.refusal = Some("learner withdrew operating control".into());
                            notes.push(Note {
                                phase: self.phase(engine.state(), now_ns),
                                detail: "withdrawal of the control snapshot committed".into(),
                                model_sha256: Some(model_sha256.clone()),
                                values: Vec::new(),
                            });
                        }
                        Err(reason) => self.status.refusal = Some(format!("control withdrawal refused: {reason}")),
                    }
                    return Ok(());
                }
            }
        }
        // The control snapshot of the installed model.
        if let Some(snapshot) = snapshot {
            let sha = snapshot_sha256.as_ref().ok_or("published snapshot lacks an identity")?;
            if snapshot.model_sha256.as_str() != model_sha256.as_str()
                || (engine.state().control_cuts_verified() && self.status.control_sha256.as_ref() == Some(sha))
            {
                return Ok(());
            }
            if !snapshot.covers(now_ns) {
                self.status.refusal = Some("published control snapshot is outside its validity".into());
                return Ok(());
            }
            // The solver's account cut can precede a fill. Same-model
            // replacements must not displace a serving snapshot with a
            // lattice that already excludes the actual obligations.
            let state = engine.state();
            if state.control_cuts_verified() && Self::covers_obligations(state, now_ns)
                && let Err(reason) = state.check_continuation_obligations(&snapshot.continuation, now_ns)
            {
                self.status.refusal = Some(format!("control replacement no longer covers current obligations: {reason}"));
                return Ok(());
            }
            let install_started = std::time::Instant::now();
            let encoded = published_control.as_ref().ok_or("published snapshot lacks its journal encoding")?;
            // An install refused while its evidence cuts are still being
            // verified is tried again each turn: the attempt checks, and
            // copies nothing of the snapshot until it is accepted.
            match engine.install_control(encoded, now_ns) {
                Ok(commit) => {
                    let install_ns = elapsed_ns(install_started);
                    if let Some(host) = &self.learning {
                        host.note_publication_delivery(publication);
                    }
                    self.note_control_bytes(encoded);
                    self.control_encoding = Some(ControlEncoding::Ready(encoded.clone()));
                    self.status.control_installs += 1;
                    self.status.last_control_cut_to_install_ns = now_ns.checked_sub(snapshot.published_at_ns);
                    self.status.control_sha256 = Some(sha.clone());
                    self.status.refusal = None;
                    notes.push(Note {
                        phase: self.phase(engine.state(), now_ns),
                        detail: "control snapshot installed".into(),
                        model_sha256: Some(model_sha256.clone()),
                        values: {
                            let mut values = control_install_values(install_ns, &commit, Some(encoded), now_ns);
                            values.push(("publication_encoding_ns", i128::from(publication.encoding_ns)));
                            values.push(("publication_delivery_ns", i128::from(u64::try_from(install_started.saturating_duration_since(publication.encoded_at).as_nanos()).unwrap_or(u64::MAX))));
                            values
                        },
                    });
                }
                Err(reason) => self.note_refusal(format!("control snapshot refused: {reason}"), notes),
            }
        }
        Ok(())
    }
    /// Record why a publication was not installed, and say so once in the
    /// run log (whose writer thread encodes and writes it): the same refusal
    /// repeats every turn while its cause lasts.
    /// Record the journal size of a control snapshot just installed.
    fn note_control_bytes(&mut self, encoded: &mm_core::engine::Encoded<mm_core::control::snapshot::ControlSnapshot>) {
        let bytes = u64::try_from(encoded.json().len()).unwrap_or(u64::MAX);
        self.status.timings.control_encoded_last_bytes = Some(bytes);
        self.status.timings.control_encoded_maximum_bytes = self.status.timings.control_encoded_maximum_bytes.max(bytes);
    }
    fn note_refusal(&mut self, refusal: String, notes: &mut Vec<Note>) {
        if self.status.refusal.as_deref() != Some(refusal.as_str()) {
            notes.push(Note { phase: self.status.phase, detail: refusal.clone(), model_sha256: self.status.model_sha256.clone(), values: Vec::new() });
        }
        self.status.refusal = Some(refusal);
    }
    /// The journal encoding of the installed control snapshot: the one it
    /// was installed with, or, for a snapshot restored from the journal,
    /// one made on a thread of its own (`None` until that has finished).
    fn installed_control_encoded(
        &mut self, installed: &Arc<mm_core::control::snapshot::ControlSnapshot>,
    ) -> Result<Option<mm_core::engine::Encoded<mm_core::control::snapshot::ControlSnapshot>>> {
        match &self.control_encoding {
            Some(ControlEncoding::Ready(encoded)) if Arc::ptr_eq(encoded.value(), installed) => {
                return Ok(Some(encoded.clone()));
            }
            Some(ControlEncoding::Pending(pending, result)) if Arc::ptr_eq(pending, installed) => {
                return match result.try_recv() {
                    Ok(result) => {
                        self.control_encoding = result.as_ref().ok().cloned().map(ControlEncoding::Ready);
                        result.map(Some)
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        self.control_encoding = None;
                        Err("control snapshot encoding thread ended without a result".into())
                    }
                };
            }
            _ => {}
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let value = Arc::clone(installed);
        std::thread::Builder::new()
            .name("control-encoding".into())
            .spawn(move || {
                crate::model_lifecycle::placement::leave_event_core();
                let _ = sender.send(value.encoded());
            })
            .map_err(|error| format!("control snapshot encoding thread: {error}"))?;
        self.control_encoding = Some(ControlEncoding::Pending(Arc::clone(installed), receiver));
        Ok(None)
    }
    fn finish(&mut self, state: &State, now_ns: u64, notes: &mut Vec<Note>) {
        let phase = self.phase(state, now_ns);
        if phase != self.status.phase {
            // The first Active phase after a retirement ends its recovery.
            let mut values = Vec::new();
            if phase == Phase::Active
                && let Some(retirement) = self.status.last_retirement.as_mut()
                && retirement.active_again_ns.is_none()
            {
                retirement.active_again_ns = Some(now_ns);
                values.push(("retirement_recovery_ns", i128::from(now_ns.saturating_sub(retirement.retired_ns))));
            }
            notes.push(Note {
                phase,
                detail: format!("{:?} -> {:?}", self.status.phase, phase),
                model_sha256: self.status.model_sha256.clone(),
                values,
            });
            self.status.phase = phase;
        }
        if self.status.epoch != state.model_epoch || self.status.installed_hawkes.is_some() != state.model.is_some() {
            let next = HawkesRevision::installed(state);
            if next.as_ref().is_some_and(|new| self.status.installed_hawkes.as_ref()
                .is_none_or(|old| old.parameters_sha256 != new.parameters_sha256))
            {
                self.status.hawkes_parameter_installs += 1;
            }
            self.status.installed_hawkes = next;
        }
        self.status.epoch = state.model_epoch;
        self.status.queue_filter_states_binding = resource_pressure::queue_filter_states_binding();
        self.status.queue_filter_ns_per_entry = resource_pressure::queue_filter_ns_per_unit();
        let window = crate::runlog::application_window();
        self.status.queue_filter_throughput_room_ns = window.map(|w| w.throughput_room_ns);
        self.status.queue_filter_transport_cpu_p99_ns = window.and_then(|w| w.transport_cpu_p99_ns);
        self.status.queue_filter_other_cpu_p99_ns = window.map(|w| w.other_cpu_p99_ns);
        self.status.queue_filter_other_apply_p99_ns = window.map(|w| w.other_p99_ns);
        self.status.queue_filter_share_ns = resource_pressure::queue_filter_share_ns(window);
        // At most a few orders are tracked: one pass, no allocation.
        self.status.queue_filter_refusals = resource_pressure::queue_filter_refusals();
        self.status.queue_filter_evaluations = resource_pressure::queue_filter_evaluations();
        // Derive the reported ratio from the exact counters in this status.
        let evaluations = self.status.queue_filter_evaluations;
        self.status.queue_filter_refusal_rate = (evaluations > 0)
            .then(|| self.status.queue_filter_refusals as f64 / evaluations as f64);
        self.status.queue_filter_refusing_orders = state.execution.filter_counts()
            .filter(|&(_, refusals, _)| refusals > 0).count() as u64;
        if let Some(control) = &state.control {
            self.status.control_published_ns = Some(control.published_at_ns);
            self.status.control_valid_until_ns = Some(control.valid_until_ns);
            self.status.continuation_evidence_sha256 = control.covers(now_ns)
                .then(|| control.continuation.evidence_sha256.clone());
        } else {
            self.status.control_published_ns = None;
            self.status.control_valid_until_ns = None;
            self.status.continuation_evidence_sha256 = None;
        }
        if phase == Phase::Active {
            self.status.refusal = None;
        } else if phase == Phase::Warming && state.model.is_some()
            && let Err(reason) = Self::memory_readiness(state, now_ns)
        {
            self.status.refusal = Some(reason);
        }
    }
    pub(crate) fn study_status(&self) -> &Status { &self.status }
    pub fn publish_status(&mut self) {
        self.writer.publish(&self.status);
    }

}
pub(crate) const STUDY_REPORT_INTERVAL: std::time::Duration = public_learner::STATUS_INTERVAL;

// A public study never issues account control snapshots. The same review
// eligibility must govern scheduling and rebuilding an unchanged law.
fn review_enabled(public_only: bool, installed_control: bool, pending_control: bool) -> bool {
    public_only || installed_control || pending_control
}

#[test]
fn public_review_does_not_wait_for_account_control() {
    assert!(review_enabled(true, false, false));
    assert!(!review_enabled(false, false, false));
    assert!(review_enabled(false, true, false));
    assert!(review_enabled(false, false, true));
}
