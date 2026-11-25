//! Automatic lifecycle of the one joint model (final design, adaptive
//! lifecycle; Jacky 2026-11-21): the service builds, activates, retires and
//! rebuilds its own `ModelRelease` from committed real evidence instead of
//! waiting for a file an operator produced offline.
//!
//! ```text
//! Bootstrapping → Warming → ModelReady → Active ↔ Recalibrating
//!                    ↑                      ↓
//!                Recovering  ←───────── Degraded
//! ```
//!
//! What it is not: a second strategy, a second WAL or a send path. `Active`
//! says the statistical model can be evaluated; whether anything may be sent
//! stays with the mode (Shadow never sends), the release's admission and the
//! account authorization, none of which this module can grant.
//!
//! Division of work:
//! - The single writer (the service loop) owns the kernel. It hands every
//!   committed batch, with the immutable Core state that batch left, to the
//!   collector, and it alone installs or retires a model, through journaled
//!   Core events (`InstallContinuous`, `ObservedPrior`, `RetireContinuous`,
//!   `PublicHistoryOrigin`).
//! - The collector thread assembles the training window from those batches
//!   with the exporter's own gates ([`Assembler`]).
//! - A fit thread, at most one at a time, runs the existing calibration and
//!   release construction (`release_calibration::calibrate`,
//!   `ReleaseBuild::build`) on an immutable snapshot of the window and the
//!   Core state at its watermark. Its result is a candidate, never a state
//!   change.
//!
//! Fixed by the instance, never learned: the contract, the mandate (absolute
//! T, capital, loss budget), the disposal policy g and the delegated risk
//! resources. A retired epoch's remaining resources bound the next one's.
pub mod evidence_checkpoint;
pub mod learner;
pub mod public_learner;

use crate::{
    Result,
    execution::Binding,
    release_builder::{Generator, SeedRequest, training_spec},
    release_calibration::Plan,
    session::{Session, TappedBatch},
    training_export::{Assembler, Dataset, handoff},
};
use mm_core::{
    contracts::ModelRelease,
    engine::{Engine, Event, State},
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
};

/// Batches waiting for the collector. Each holds a Core state whose large
/// collections are shared with the kernel's own; the bound limits how far
/// the collector may fall behind before the window records a break.
const COLLECTOR_QUEUE: usize = 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// The evaluation mandate `release-plan --mandate` takes: a
    /// [`Generator`] without `contract`, `joint.seed` and
    /// `joint.seed_catalog`, which the lifecycle supplies from the bound
    /// contract and the committed Core state. Its `expires_ns` is the
    /// instance's absolute T; with a path-risk contract the kernel also
    /// requires it to equal the Core mandate's.
    pub mandate: serde_json::Value,
    /// Declared deployment latency of the generated Hawkes plan (s).
    pub execution_latency_seconds: f64,
    /// Accepted records the window must hold before the first fit, and the
    /// new ones required before another attempt. A resource bound on how
    /// often the fit thread runs, not a claim that so many records suffice:
    /// a fit that cannot qualify fails and the window keeps growing.
    pub minimum_records: u64,
    /// Retained wire bytes of one window generation. The window holds the
    /// current generation and the one before it.
    pub window_wire_bytes: usize,
    /// Maximum audited receipts per generation, including canonical-only replay.
    /// Defaults to the window needed for one fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_receipts: Option<usize>,
    /// State directory of the independent WAL learner for this instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learner_directory: Option<PathBuf>,
    /// Where built releases are kept (`release-<epoch>-<artifact hash>.json`).
    /// Default: `model/` next to the core WAL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<PathBuf>,
    /// Misfit monitoring and automatic replacement of an active model.
    /// Absent: an active model is only ever retired (gap, fault, restart).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade: Option<UpgradePolicy>,
    /// Real own-order evidence of this instance's Core WAL enters every
    /// model build: matured attempts, fills, censored cancellations and
    /// markouts are scored and bound into the release exactly as
    /// `calibrate-release --action-evidence` does. Absent: builds use public
    /// evidence only and no own action is qualified by them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_orders: Option<OwnOrderPolicy>,
    /// Address-space limit (bytes) of the process that calibrates and builds
    /// a model (`run_build_job`). The build runs outside the service
    /// process, so exhausting this limit ends that build and nothing else;
    /// the service reports the refusal and keeps its installed model.
    /// Absent: the build process has no limit of its own and is only the
    /// first the kernel's OOM killer takes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder_memory_bytes: Option<u64>,
    /// A cgroup v2 directory the operator has prepared and delegated to the
    /// service user (its `memory.max`, `cpu.max` and the like set as the
    /// host allows). Given, the build process moves itself into it before
    /// it reads its job, and refuses to build if it cannot: the limits are
    /// then on resident memory and are the kernel's, not this program's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder_cgroup: Option<PathBuf>,
    /// How long the Trader waits for the independent Learner's answer to
    /// one build request (s). The wait runs on the fit thread, never on the
    /// single writer; the Learner itself waits for its build process to
    /// end. A full-scale build on a small host takes longer than the
    /// default, and a deadline shorter than the build means no candidate is
    /// ever installed: each request is abandoned and the next starts over.
    /// Absent: 300.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder_seconds: Option<u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnOrderPolicy {
    pub qualification: crate::action_evidence::QualificationPlan,
    /// Time after which an own-order outcome is treated as matured (ns).
    pub maturity_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_directory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum_commands: Option<usize>,
}
impl OwnOrderPolicy {
    fn command_capacity(&self) -> usize { self.maximum_commands.unwrap_or(65_536) }
}
/// When an active model is judged misfit, and what a replacement must show.
/// These are the instance's confidence and resource requirements: declared,
/// not learned, and never a schedule (no model is rebuilt because time passed).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpgradePolicy {
    /// Evidence records after activation whose mean log predictive score is
    /// the model's own reference level.
    pub baseline_records: u64,
    /// One-sided CUSUM of the shortfall of each record's log score below the
    /// reference: `allowance` (nats per record) is the shortfall tolerated
    /// without accumulating; at `rebuild_threshold` (nats) a candidate is
    /// built; at `stop_threshold` the model is declared invalid and its
    /// epoch ends, so no new risk is evaluated on a failed prediction.
    pub allowance: f64,
    pub rebuild_threshold: f64,
    pub stop_threshold: f64,
    /// Evidence records after the candidate's seed, unseen by its fit, on
    /// which it is scored against the installed model.
    pub scoring_records: u64,
    /// Log score (nats, summed over those records) the candidate must gain
    /// over the installed model to replace it.
    pub minimum_log_score_gain: f64,
    /// Records the single writer may refilter itself at activation; a longer
    /// catch-up returns to the worker.
    pub catch_up_records: usize,
    /// Committed records retained while a candidate is scored. A candidate
    /// whose scoring outlasts it is abandoned, never installed on a guess.
    pub history_records: usize,
}
impl UpgradePolicy {
    fn validate(&self) -> Result<()> {
        let positive = |x: f64| x.is_finite() && x > 0.0;
        if self.baseline_records == 0
            || !(self.allowance.is_finite() && self.allowance >= 0.0)
            || !positive(self.rebuild_threshold)
            || !(self.stop_threshold.is_finite() && self.stop_threshold > self.rebuild_threshold)
            || self.scoring_records == 0
            || !self.minimum_log_score_gain.is_finite()
            || self.catch_up_records == 0
            || self.history_records < self.catch_up_records
        {
            return Err("invalid model upgrade policy".into());
        }
        Ok(())
    }
}
impl Policy {
    fn receipt_capacity(&self) -> usize {
        self.window_receipts.unwrap_or_else(|| usize::try_from(self.minimum_records).unwrap_or(usize::MAX))
    }
    pub fn validate(&self) -> Result<()> {
        if self.learner_directory.as_ref().is_some_and(|d| !d.is_absolute()) || self.receipt_capacity() == 0 || !self.mandate.is_object()
            || !(self.execution_latency_seconds.is_finite()
                && self.execution_latency_seconds > 0.0)
            || self.minimum_records == 0
            || self.window_wire_bytes == 0
            || self.window_wire_bytes > crate::training_export::MAXIMUM_DATASET_WIRE_BYTES / 3
            || self.builder_memory_bytes == Some(0)
            || self.builder_seconds == Some(0)
        {
            return Err(
                "invalid model lifecycle policy: mandate object, positive latency and record \
                 bound, a window generation of at most a third of the dataset wire bound, and \
                 a positive builder memory limit and build wait when one is given"
                    .into(),
            );
        }
        if self.mandate.get("depth_ahead_levels").is_some()
            && self
                .mandate
                .get("depth_ahead_lots")
                .is_some_and(|lots| lots.as_array().is_none_or(|a| !a.is_empty()))
        {
            return Err(
                "the lifecycle mandate gives depth_ahead_levels (measured) or depth_ahead_lots (declared), not both"
                    .into(),
            );
        }
        if self.mandate.get("contract").is_some()
            || self
                .mandate
                .get("joint")
                .is_some_and(|j| j.get("seed").is_some() || j.get("seed_catalog").is_some())
        {
            return Err(
                "the lifecycle mandate carries no contract, seed or seed catalog: they come \
                 from the bound contract and the committed Core state"
                    .into(),
            );
        }
        if let Some(upgrade) = &self.upgrade {
            upgrade.validate()?;
        }
        if self.own_orders.as_ref().is_some_and(|own| own.maturity_ns == 0 || own.command_capacity() == 0 || own.checkpoint_directory.as_ref().is_some_and(|path| !path.is_absolute())) {
            return Err("own-order evidence maturity must be positive".into());
        }
        self.schema().map(|_| ())
    }
    /// The observation schema of the mandate: what the session's tap quantizes with.
    pub fn schema(&self) -> Result<mm_core::observation::Schema> {
        let schema: mm_core::observation::Schema = serde_json::from_value(
            self.mandate
                .get("schema")
                .cloned()
                .ok_or("lifecycle mandate lacks an observation schema")?,
        )
        .map_err(|e| format!("lifecycle mandate schema: {e}"))?;
        schema.validate()?;
        Ok(schema)
    }
    fn expires_ns(&self) -> Result<u64> {
        self.mandate
            .get("expires_ns")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| "lifecycle mandate lacks a finite absolute expires_ns (T)".into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// No model and no evidence window yet.
    Bootstrapping,
    /// Collecting evidence and fitting; no model is installed.
    Warming,
    /// A verified model is installed or about to be; its prior is not formed.
    ModelReady,
    /// The installed model's posterior is being filtered and evaluated.
    Active,
    /// Active, with a replacement candidate being built or scored.
    Recalibrating,
    /// The installed model cannot be evaluated; no new risk.
    Degraded,
    /// The failed epoch was retired; evidence for the next is being collected.
    Recovering,
}

/// What the operator reads (`model_lifecycle.json`, run log).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub phase: Phase,
    /// Declared fit resolution, scoped to this mandate and absolute horizon.
    pub latency_assumption_seconds: f64,
    pub latency_assumption_expires_ns: u64,
    pub latency_source: String,
    /// Model epochs installed on this journal (Core `model_epoch`).
    pub epoch: u64,
    pub artifact_hash: Option<String>,
    pub calibration_version: Option<String>,
    /// Core sequence of the state the installed model was seeded from.
    pub evidence_watermark: Option<u64>,
    pub window_records: u64,
    #[serde(default)]
    pub collected_records: u64,
    pub window_wire_bytes: u64,
    /// Why committed batches ended an evidence sequence instead of becoming
    /// records, by reason (the most frequent). A window that receives batches
    /// and holds no records says here which gate refused them.
    #[serde(default)]
    pub window_breaks: std::collections::BTreeMap<String, u64>,
    /// Batches the service could not hand to the collector (its queue was
    /// full), and those the collector then read back from the committed
    /// journal. The difference was lost to the window as its own lag
    /// (`worker_lag_unrecovered` in `window_breaks`), never as a source gap.
    pub dropped_batches: u64,
    #[serde(default)]
    pub recovered_batches: u64,
    /// Records of the window that carry an exchange-timed aggressor trade,
    /// buy and sell: the events of the physical-time Hawkes fit. A fit is
    /// not started while they cannot suffice (`Lifecycle::fit_possible`).
    #[serde(default)]
    pub window_aggressor_events: [u64; 2],
    /// The installed model's physical Hawkes law scored on the stream since
    /// its installation (`joint::online`): per channel the events, Σ ln λ
    /// and the compensator over covered exchange-clock time. Events over
    /// compensator near 1 is the law still describing that channel's rate;
    /// the state is versioned and bound to the law, and a restarted service
    /// continues it for the same law. A diagnostic of prediction, not a
    /// decision input. None without an installed model that has such a law.
    #[serde(default)]
    pub online_statistics: Option<mm_core::joint::online::OnlineStats>,
    /// Why the online statistics stopped, if they did.
    #[serde(default)]
    pub online_statistics_failure: Option<String>,
    pub fits_started: u64,
    pub fits_failed: u64,
    pub last_fit_failure: Option<String>,
    pub fit_running: bool,
    /// Why there is no usable model now, in the builder's or kernel's words.
    pub refusal: Option<String>,
    /// The built release passed `build_diagnostic` only (Shadow): it is not
    /// production-admitted and can never authorize a send.
    pub diagnostic_only: bool,
    pub retired_epochs: u64,
    /// Mean log predictive score per evidence record the active model is
    /// held to, and the accumulated shortfall below it (nats).
    pub reference_log_score: Option<f64>,
    pub misfit_cusum: f64,
    /// Replacements installed, and candidates that did not earn it.
    pub upgrades: u64,
    pub upgrades_refused: u64,
    /// The last replacement decision, with its prequential scores.
    pub last_upgrade: Option<String>,
    /// Wall time (ms) the last installed candidate waited between being
    /// built and being installed, and the installed model between its
    /// installation and its prior forming. Diagnostic readings of this
    /// process's monotonic clock; nothing is decided from them.
    #[serde(default)]
    pub candidate_wait_ms: Option<u64>,
    #[serde(default)]
    pub prior_wait_ms: Option<u64>,
    pub send_authorized: bool,
}

/// A built release with the evidence identity it was built from.
pub struct Candidate {
    /// Validated (Shadow) or admitted (Real) by the fit thread that built it.
    pub release: mm_core::contracts::CheckedRelease,
    /// The release, durable on disk since the fit thread built it
    /// (`stage_release`): installing it renames this file.
    pub staged: PathBuf,
    pub calibration_version: String,
    pub dataset_sha256: String,
    /// Core sequence of the seed state.
    pub watermark: u64,
    /// Fingerprint of ledger, orders and commands at the seed state.
    pub account: String,
    pub diagnostic_only: bool,
    /// Memory and time of the build process by stage.
    pub stages: Vec<mm_core::joint::build_stage::StageRecord>,
}

enum Item {
    Batch {
        batch: Box<TappedBatch>,
        raw: Option<Vec<u8>>,
        /// One or more batches before this one could not be handed over
        /// (the queue was full): the collector reads them back from the
        /// committed journal before taking this one.
        resume: bool,
    },
    /// Build a candidate at this state from the window; with the durable
    /// journal cut the state belongs to, for the own-order evidence export.
    Fit(Box<State>, (u64, [u8; 32]), Option<usize>),
    /// Continue a candidate's historical refilter: through a journal cut
    /// (read-only, from the Core WAL) or over records the writer retained.
    Score(Box<ScoreJob>),
}
struct ScoreJob {
    external_state: Option<Box<State>>,
    refilter: mm_core::engine::Refilter,
    cut: Option<(u64, [u8; 32])>,
    records: Vec<mm_core::engine::HistoryRecord>,
    core_wal: PathBuf,
    maximum_record_bytes: usize,
}

#[derive(Serialize, Deserialize)]
struct Progress {
    collected: u64,
    records: u64,
    wire_bytes: u64,
    breaks: std::collections::BTreeMap<String, u64>,
    refusal: Option<String>,
    /// Batches read back from the committed journal after a handover lag.
    recovered: u64,
    aggressor_events: [u64; 2],
    online: Option<mm_core::joint::online::OnlineStats>,
    online_failure: Option<String>,
}

enum Report {
    LearnerUnavailable(String),
    Progress(Progress),
    Candidate {
        candidate: Box<Candidate>,
        /// In-place fits may only feed the prospective upgrade for this epoch.
        upgrade_epoch: Option<u64>,
    },
    FitFailed(String),
    Scored(Box<mm_core::engine::Refilter>),
    ScoreFailed(String),
}

fn account_fingerprint(state: &State) -> Result<String> {
    mm_core::joint::controller::fingerprint(&(&state.ledger, &state.orders, &state.commands))
}

/// The mandate completed by the bound contract and the actual seed at `state`.
fn generator(policy: &Policy, binding: &Binding, state: &State) -> Result<Generator> {
    let mut value = policy.mandate.clone();
    let request: SeedRequest = serde_json::from_value(value.clone())
        .map_err(|e| format!("lifecycle mandate (seed fields): {e}"))?;
    let (seed, catalog) = crate::release_builder::joint_seed_from_state(&request, state)?;
    let object = value.as_object_mut().ok_or("mandate must be a JSON object")?;
    // Market volume in front of an order behind the touch, measured from
    // the committed book at the seed state when the mandate asks for it.
    if let Some(levels) = object.remove("depth_ahead_levels") {
        let levels = levels
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or("mandate depth_ahead_levels must be a positive level count")?;
        // One level further than the depth in front, so the queue at an
        // order's own level is measured for every distance cell 0..=D.
        let cumulative = depth_ahead_lots(state, levels + 1)?;
        let queue: Vec<i64> = std::iter::once(0)
            .chain(cumulative.iter().copied())
            .collect::<Vec<_>>()
            .windows(2)
            .map(|w| (w[1] - w[0]).max(0))
            .collect();
        object.insert(
            "depth_ahead_lots".into(),
            serde_json::to_value(&cumulative[..levels]).map_err(|e| e.to_string())?,
        );
        object.insert(
            "queue_level_lots".into(),
            serde_json::to_value(queue).map_err(|e| e.to_string())?,
        );
        // The post price domain is every distance cell the measurement
        // covers: the touch and each level behind it up to the measured
        // depth (the last cell stands for every greater distance). A price
        // beyond it would be valued with an unmeasured book.
        if object.contains_key("post_offsets") {
            return Err("lifecycle mandate must not give post_offsets: the post price domain is the measured book's distance cells".into());
        }
        let offsets: Vec<i64> = (0..=levels as i64).map(|k| -k).collect();
        object.insert(
            "post_offsets".into(),
            serde_json::to_value(offsets).map_err(|e| e.to_string())?,
        );
    } else {
        return Err("lifecycle mandate needs depth_ahead_levels: the book in front of and at an order's level is measured from the seed state".into());
    }
    object.insert(
        "contract".into(),
        serde_json::to_value(&binding.contract).map_err(|e| e.to_string())?,
    );
    let joint = object
        .get_mut("joint")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("mandate joint contract must be an object to receive the real seed")?;
    joint.insert(
        "seed".into(),
        serde_json::to_value(&seed).map_err(|e| e.to_string())?,
    );
    joint.insert(
        "seed_catalog".into(),
        serde_json::to_value(&catalog).map_err(|e| e.to_string())?,
    );
    let mut generator: Generator =
        serde_json::from_value(value).map_err(|e| format!("lifecycle mandate: {e}"))?;
    // The decision solver's state capacity is a machine budget, not a
    // model term: the memory this process may still use, shared by the two
    // consumers that can peak together (a decision's solve and a model's
    // installation with its refilter), over the measured size of one
    // solver state (the seed posterior as serialized). The mandate's value
    // is replaced.
    if let Some(states) = solver_state_budget(&seed)? {
        if let Some(joint) = generator.joint.as_mut() {
            joint.options.maximum_states = states;
            joint.generated_exit.options.maximum_states = states;
        }
    }
    if generator.sizing.is_some() {
        let mark = state
            .official_mark
            .as_ref()
            .ok_or("a capital-sized mandate needs the official mark")?
            .price_atoms;
        // The account snapshot of the seed state: present only where an
        // account is reconciled (Real). Public Shadow has none.
        let account = state
            .health
            .as_ref()
            .map(mm_core::joint::generated::AccountResources::of);
        crate::release_builder::resolve_sizing(&mut generator, mark, account)?;
    }
    // A mandate without its own fitted reduce-only law gets the one the
    // seed book implies (`reduce_from_book`, NotIdentified), so disposal of
    // every supported inventory is valued from the market as it is.
    let derive_reduce = generator
        .joint
        .as_ref()
        .is_some_and(|joint| joint.reduce.is_none())
        && generator.maximum_inventory_lots > 0;
    if derive_reduce {
        let book = &state.book;
        let coverage = book.coverage.as_ref().ok_or("IOC depth lacks coverage bounds")?;
        if book.invalid.is_some() {
            return Err("IOC depth needs a synchronized book".into());
        }
        let units = state.config.contract.units();
        let own = state.own_displayed_bounds()?;
        let levels = |side: i8| -> Result<Vec<(i64, i64)>> {
            let rows: Box<dyn Iterator<Item = (&i64, &i64)> + '_> = if side > 0 {
                Box::new(book.bids.iter().rev().take_while(|(p, _)| **p > coverage.bid_floor))
            } else {
                Box::new(book.asks.iter().take_while(|(p, _)| **p < coverage.ask_ceiling))
            };
            let mut touch = None;
            let mut depth = Vec::new();
            for (&price, &volume) in rows {
                let best = *touch.get_or_insert(price);
                let distance = best.abs_diff(price);
                if distance % units.tick as u64 != 0 || volume < 0 {
                    return Err("invalid price or volume in IOC book".into());
                }
                let reserved = own.get(&(i64::from(side), price)).copied().unwrap_or(0);
                let external = (i128::from(volume) - reserved).max(0) as i64;
                let lots = external / units.lot;
                if lots > 0 {
                    depth.push((i64::try_from(distance / units.tick as u64)
                        .map_err(|_| "IOC depth offset overflow")?, lots));
                }
            }
            Ok(depth)
        };
        let bids = levels(1)?;
        let asks = levels(-1)?;
        let reduce = mm_core::joint::generated::reduce_from_book(&generator, [&bids, &asks])?;
        if let Some(joint) = generator.joint.as_mut() {
            joint.reduce = Some(reduce);
        }
    }
    Ok(generator)
}

/// Recursively calibrate the physical own-order execution law from the same
/// evidence that drives the release. Filled observations update queue
/// exposure, while closed and maturity-censored observations contribute
/// survival exposure. The resulting parameters feed the FIFO kernel directly.
fn fit_own_recursive_execution(
    g: &mut Generator,
    own: &crate::action_evidence::Dataset,
) -> Result<()> {
    use crate::action_evidence::Censoring;
    let mut filled = 0.0;
    let mut exposed = 0.0;
    let mut partial = 0.0;
    let mut total_lots = 0.0;
    let mut latencies = Vec::new();
    for observation in &own.observations {
        if observation.attempted_commands == 0 {
            continue;
        }
        let duration = observation.mature_ns.saturating_sub(observation.decision_ns) as f64 / 1e9;
        let quantity = observation.filled_quantity.unsigned_abs() as f64;
        match observation.censoring {
            Censoring::Filled => {
                exposed += duration.max(1e-6) * observation.attempted_commands as f64;
                if quantity > 0.0 {
                    filled += 1.0;
                    total_lots += quantity;
                }
            }
            Censoring::Closed | Censoring::ActiveAtMaturity => {
                exposed += duration.max(1e-6) * observation.attempted_commands as f64;
            }
            Censoring::AmendCancelled => {
                exposed += duration.max(1e-6) * observation.attempted_commands as f64 * 0.5;
            }
            Censoring::Rejected => {}
        }
        if observation.partial_fill {
            partial += 1.0;
        }
        if observation.commands_resolved {
            if let Some(ns) = observation.notification_latency_ns {
                let seconds = ns as f64 / 1e9;
                if seconds.is_finite() && seconds > 0.0 {
                    latencies.push(seconds);
                }
            }
        }
    }
    if !(exposed.is_finite() && exposed > 0.0) {
        return Ok(());
    }
    let failures = (exposed - filled).max(0.0);
    let fill_probability = (1.0 + filled) / (2.0 + filled + failures);
    let partial_probability = (1.0 + partial) / (2.0 + filled + partial + failures);
    let scale = (1.0 - fill_probability).clamp(0.05, 1.0);
    for (index, level) in g.queue_level_lots.iter_mut().enumerate() {
        let prior = (*level).max(0) as f64;
        let observed = total_lots / (filled + 1.0) * (index + 1) as f64 * scale;
        *level = (0.9 * prior + 0.1 * observed.max(0.0)).round() as i64;
    }
    if !latencies.is_empty() {
        let mean = latencies.iter().sum::<f64>() / latencies.len() as f64;
        if mean.is_finite() && mean > 0.0 {
            g.receipt_seconds = 0.9 * g.receipt_seconds.max(0.0) + 0.1 * mean;
            g.activation_seconds = (g.receipt_seconds * 0.5).min(g.receipt_seconds);
        }
    }
    g.own_execution = mm_core::joint::belief_qvi::LawProvenance::Fitted {
        evidence_sha256: mm_core::joint::controller::fingerprint(&(
            "own-execution-recursive-v2", &own.wal_sha256, own.last_wal_sequence,
            own.observations.len(), filled, failures, partial_probability, total_lots,
        ))?,
    };
    Ok(())
}

/// The own command delays from real own commands: the attempt-to-receipt
/// round trip of every complete single-command decision in the evidence
/// (`Observation::notification_latency_ns`). Identified when the mean's
/// lower confidence bound (z standard errors, the generator's z) is still
/// positive; then the receipt delay is the mean round trip and the
/// activation delay half of it (local timestamps alone do not separate the
/// two legs), with the provenance naming the evidence. Otherwise the
/// generator keeps its NotIdentified delays.
fn fit_command_delays(
    g: &mut Generator,
    own: &crate::action_evidence::Dataset,
) -> Result<()> {
    let samples: Vec<f64> = own
        .observations
        .iter()
        .filter(|o| o.attempted_commands == 1 && o.commands_resolved)
        .filter_map(|o| o.notification_latency_ns)
        .map(|ns| ns as f64 / 1e9)
        .collect();
    if samples.len() < 2 {
        return Ok(());
    }
    let n = samples.len() as f64;
    let mean = samples.iter().sum::<f64>() / n;
    let variance = samples.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
    let se = (variance / n).sqrt();
    if !(mean.is_finite() && mean > 0.0 && mean - g.z * se > 0.0) {
        return Ok(());
    }
    g.receipt_seconds = mean;
    g.activation_seconds = mean / 2.0;
    g.command_delays = mm_core::joint::belief_qvi::LawProvenance::Fitted {
        evidence_sha256: mm_core::joint::controller::fingerprint(&(
            "own-command-round-trip-v1",
            &own.wal_sha256,
            own.last_wal_sequence,
            samples.len(),
            mean,
            se,
        ))?,
    };
    Ok(())
}

/// The post-fill displacement from real own fills: for every fill of a
/// matured decision, the official mark at maturity against the fill price,
/// signed in the order's favour, in basis points of the fill price. Fills
/// of one decision are one cluster (they share the path). Identified with
/// at least two decisions and a finite cluster standard error; the release
/// then takes the lower bound mean − z·se, never more favourable than the
/// evidence, with the provenance naming it.
fn fit_own_markout(g: &mut Generator, own: &crate::action_evidence::Dataset) -> Result<()> {
    let mut clusters: Vec<(f64, f64)> = Vec::new(); // (sum of bp, fills)
    for observation in &own.observations {
        let mark = observation.mature_mark_atoms as f64;
        if !(mark > 0.0) {
            continue;
        }
        let mut sum = 0.0;
        let mut count = 0.0;
        for fill in &observation.fills {
            let price = fill.trade.price as f64;
            if !(price > 0.0) || fill.trade.side == 0 {
                continue;
            }
            sum += fill.trade.side as f64 * (mark - price) / price * 1e4;
            count += 1.0;
        }
        if count > 0.0 {
            clusters.push((sum, count));
        }
    }
    if clusters.len() < 2 {
        return Ok(());
    }
    let fills: f64 = clusters.iter().map(|(_, n)| n).sum();
    let mean = clusters.iter().map(|(s, _)| s).sum::<f64>() / fills;
    let variance = clusters
        .iter()
        .map(|(s, n)| (s - n * mean).powi(2))
        .sum::<f64>()
        / (fills * fills);
    let se = variance.sqrt();
    if !(mean.is_finite() && se.is_finite()) {
        return Ok(());
    }
    let evidence = mm_core::joint::controller::fingerprint(&(
        "own-fill-markout-v1",
        &own.wal_sha256,
        own.last_wal_sequence,
        own.maturity_ns,
        clusters.len(),
        mean,
        se,
    ))?;
    g.displacement_bp = mean - g.z * se;
    g.displacement_evidence_sha256 = Some(evidence.clone());
    g.markout = mm_core::joint::belief_qvi::LawProvenance::Fitted { evidence_sha256: evidence };
    Ok(())
}

/// The ordinary exit cost from real own disposal cycles: a cycle that began
/// holding inventory with no open order and was closed by approved disposal
/// decisions costs its marked-wealth change to flat, in ticks per lot held.
/// Identified with at least two cycles and a finite standard error; the
/// release takes the upper bound mean + z·se (never cheaper than the
/// evidence) as `exit_ticks`, with the provenance naming it.
fn fit_own_exit_cost(g: &mut Generator, own: &crate::action_evidence::Dataset) -> Result<()> {
    let units = g.contract.units();
    let tick_lot = g.contract.notional(units.tick, units.lot)? as f64;
    if !(tick_lot > 0.0) {
        return Ok(());
    }
    let samples: Vec<f64> = own
        .settled_cycles
        .iter()
        .filter(|cycle| cycle.approved_disposal_decisions > 0 && !cycle.used_unbound_exit)
        .filter_map(|cycle| {
            let start = cycle.initial_exposure.as_ref()?;
            let lots = (start.position_atoms.unsigned_abs() / units.lot.unsigned_abs()) as f64;
            let change = cycle.observed_marked_wealth_change_atoms?;
            (lots > 0.0 && start.open_orders.is_empty())
                .then(|| -(change as f64) / (lots * tick_lot))
        })
        .collect();
    if samples.len() < 2 {
        return Ok(());
    }
    let n = samples.len() as f64;
    let mean = samples.iter().sum::<f64>() / n;
    let se = (samples.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0) / n).sqrt();
    let upper = mean + g.z * se;
    if !(upper.is_finite() && se.is_finite()) {
        return Ok(());
    }
    g.exit_ticks = upper.max(0.0);
    g.exit_cost = mm_core::joint::belief_qvi::LawProvenance::Fitted {
        evidence_sha256: mm_core::joint::controller::fingerprint(&(
            "own-disposal-cost-v1",
            &own.wal_sha256,
            own.last_wal_sequence,
            samples.len(),
            mean,
            se,
        ))?,
    };
    Ok(())
}

/// States the decision solver may hold: (memory limit − resident memory)
/// / 2 / bytes per state. The limit is the process's cgroup `memory.max`,
/// or the host's MemTotal without one; None where neither can be read
/// (not Linux), when the mandate's capacity stands.
fn solver_state_budget(seed: &impl Serialize) -> Result<Option<usize>> {
    fn read(path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
    fn kib(field: &str, text: &str) -> Option<u64> {
        text.lines()
            .find(|line| line.starts_with(field))?
            .split_whitespace()
            .nth(1)?
            .parse::<u64>()
            .ok()
            .map(|k| k * 1024)
    }
    let cgroup_limit = read("/proc/self/cgroup")
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("0::"))
                .map(|path| path.trim().to_owned())
        })
        .and_then(|path| read(&format!("/sys/fs/cgroup{path}/memory.max")))
        .and_then(|text| text.trim().parse::<u64>().ok());
    let limit = match cgroup_limit {
        Some(limit) => limit,
        None => match read("/proc/meminfo").and_then(|t| kib("MemTotal:", &t)) {
            Some(total) => total,
            None => return Ok(None),
        },
    };
    let resident = read("/proc/self/status")
        .and_then(|t| kib("VmRSS:", &t))
        .unwrap_or(0);
    let per_state = serde_json::to_vec(seed).map_err(|e| e.to_string())?.len().max(1) as u64;
    let states = limit.saturating_sub(resident) / 2 / per_state;
    Ok(Some(usize::try_from(states).unwrap_or(usize::MAX).max(1)))
}

/// Cumulative resting volume (lots) of the first 1..=`levels` price ticks of
/// the committed book, from each side's best quote inward to the book, the
/// two sides averaged: what an aggressor trade must consume before it
/// reaches an order that many ticks behind its touch. A measurement of the
/// seed state's book, not a time average; refused when the book is invalid
/// or its coverage does not reach that far.
fn depth_ahead_lots(state: &State, levels: usize) -> Result<Vec<i64>> {
    let book = &state.book;
    if book.invalid.is_some() {
        return Err("depth ahead: the committed book is invalid".into());
    }
    let coverage = book
        .coverage
        .as_ref()
        .ok_or("depth ahead: the book has no coverage bounds")?;
    let units = state.config.contract.units();
    let (tick, lot) = (units.tick, units.lot);
    let best_bid = *book.bids.iter().next_back().ok_or("depth ahead: no bid")?.0;
    let best_ask = *book.asks.iter().next().ok_or("depth ahead: no ask")?.0;
    let mut out = Vec::with_capacity(levels);
    for k in 1..=levels {
        let reach = i64::try_from(k)
            .ok()
            .and_then(|k| k.checked_mul(tick))
            .ok_or("depth ahead: level overflow")?;
        let (floor, ceiling) = (best_bid - reach, best_ask + reach);
        if floor < coverage.bid_floor || ceiling > coverage.ask_ceiling {
            return Err(format!(
                "depth ahead: book coverage does not reach {k} ticks behind the touch"
            ));
        }
        let bids: i128 = book
            .bids
            .iter()
            .rev()
            .take_while(|(price, _)| **price > floor)
            .map(|(_, volume)| i128::from(*volume))
            .sum();
        let asks: i128 = book
            .asks
            .iter()
            .take_while(|(price, _)| **price < ceiling)
            .map(|(_, volume)| i128::from(*volume))
            .sum();
        // Mean of the two sides in lots, rounded up: no fill is claimed on
        // volume that is not there.
        let atoms = (bids + asks + 1) / 2;
        let lots = (atoms + i128::from(lot) - 1) / i128::from(lot);
        out.push(i64::try_from(lots).map_err(|_| "depth ahead: volume overflow")?);
    }
    Ok(out)
}

/// Build job header. The window follows it as a stream of audit receipts
/// and annotated records under the seed's prior.
#[derive(Serialize)]
struct BuildJobRef<'a> {
    policy: &'a Policy,
    generator: &'a Generator,
    shadow: bool,
    directory: &'a Path,
    /// Own-order evidence of the Core journal through the seed's cut, when
    /// the policy asks for it and the instance has any.
    #[serde(skip)]
    own_orders: Option<crate::action_evidence::Dataset>,
    /// SHA-256 of the dataset's full encoding, taken where it was assembled
    /// and checked (`prepare_live_window`).
    dataset_sha256: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildJob {
    policy: Policy,
    generator: Generator,
    shadow: bool,
    directory: PathBuf,
    #[serde(skip)]
    own_orders: Option<crate::action_evidence::Dataset>,
    dataset_sha256: String,
}
/// What the build process answers on its standard output. The release
/// itself is the staged file: the service reads and checks it again.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildOutcome {
    pub staged: PathBuf,
    pub artifact_hash: String,
    pub calibration_version: String,
    pub dataset_sha256: String,
    /// Memory and time of the build by stage (`build_stage`), in the order
    /// the stages ran. Absent in answers written before the field existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stages: Vec<mm_core::joint::build_stage::StageRecord>,
}

/// How the service names the cgroup of `Policy::builder_cgroup` to the build
/// process: the job itself is read only after the process has entered it.
const BUILD_CGROUP_VARIABLE: &str = "MM_MODEL_BUILD_CGROUP";

/// The build process (`model-build`): calibrates and builds a release from
/// the job on `input` and stages it durably. The same calls, in the same
/// order, as `release-plan`, `calibrate-release` and `build-release`;
/// nothing here is a shortened model. It holds no credentials, opens no
/// connection, reads no journal and writes only the staged release file. It marks itself as
/// the kernel's first choice when memory runs out, so that a build which
/// outgrows the host ends alone.
pub fn run_build_job(input: impl std::io::Read) -> Result<BuildOutcome> {
    lower_priority();
    #[cfg(target_os = "linux")]
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
    // Before anything is allocated for the job: a requested cgroup that
    // cannot be entered is a refusal, never a build without its limits.
    if let Some(cgroup) = std::env::var_os(BUILD_CGROUP_VARIABLE) {
        let procs = Path::new(&cgroup).join("cgroup.procs");
        std::fs::write(&procs, std::process::id().to_string())
            .map_err(|e| format!("model build: cannot enter cgroup {}: {e}", procs.display()))?;
    }
    mm_core::joint::build_stage::start();
    mm_core::joint::build_stage::enter("DatasetDecode");
    let mut stream = handoff::Reader::new(std::io::BufReader::with_capacity(1 << 20, input));
    let mut job: BuildJob = stream.read_frame("job header")?;
    job.own_orders = stream.read_own_orders()?;
    job.policy.validate()?;
    let BuildJob {
        policy,
        generator,
        shadow,
        directory,
        own_orders,
        dataset_sha256,
    } = job;
    let dataset = stream.read_dataset()?;
    mm_core::joint::build_stage::count("sequences", dataset.sequences.len());
    mm_core::joint::build_stage::count(
        "records",
        dataset.sequences.iter().map(|s| s.received.len()).sum(),
    );
    mm_core::joint::build_stage::count("receipts", dataset.receipt_audit.len());
    let mut generator = generator;
    if let Some(own) = own_orders.as_ref() {
        fit_own_recursive_execution(&mut generator, own)?;
        fit_command_delays(&mut generator, own)?;
        fit_own_markout(&mut generator, own)?;
        fit_own_exit_cost(&mut generator, own)?;
    }
    let plan = Plan {
        qualification: policy
            .own_orders
            .as_ref()
            .map(|own| own.qualification.clone()),
        paired_qualification: Vec::new(),
        paired_source_wal: None,
        template: None,
        holdout_fraction: generator.holdout_fraction,
        hawkes: Some(crate::release_builder::generated_hawkes_plan(
            &generator,
            policy.execution_latency_seconds,
        )?),
        generate: Some(generator),
        diffusion: vec![],
        mean_reverting: vec![],
        latency: vec![],
        observed: None,
    };
    let (request, report) = crate::release_calibration::calibrate_prepared_window(
        &plan,
        &dataset,
        dataset_sha256,
        own_orders.as_ref(),
    )?;
    drop(own_orders);
    // The fits are done: the window and the plan's generator are not read
    // by the solve, which is the other large allocation of a build.
    drop(dataset);
    drop(plan);
    return_freed_memory();
    // Real requires production admission. Shadow may inspect a structurally
    // valid release whose error terms are explicitly Unknown; it says so.
    let release = request.build_checked(shadow)?;
    mm_core::joint::build_stage::enter("StageRelease");
    let staged = stage_release(&directory, &release)?;
    Ok(BuildOutcome {
        staged,
        artifact_hash: release.artifact_hash.clone(),
        calibration_version: report.calibration_version.clone(),
        dataset_sha256: report.dataset_sha256.clone(),
        stages: mm_core::joint::build_stage::finish(),
    })
}

/// Runs one build in its own process and loads what it staged. The job is
/// streamed to the process, never held encoded. The process dies with this
/// thread's process (Linux), is confined to `memory_bytes` of address space
/// when given, and whatever ends it (a refusal, the limit, the kernel's OOM
/// killer) is reported as this build's failure: the service keeps running
/// with the model it has.
fn build_in_process(
    binding: &Binding,
    mut job: BuildJobRef<'_>,
    dataset: Dataset,
    state: &State,
) -> Result<Candidate> {
    use std::io::Write;
    fn name<T: clap::ValueEnum>(value: &T) -> Result<String> {
        Ok(value
            .to_possible_value()
            .ok_or("model build: venue or environment has no command-line name")?
            .get_name()
            .to_owned())
    }
    let executable = std::env::current_exe().map_err(|e| format!("model build: {e}"))?;
    let mut command = std::process::Command::new(executable);
    command
        .arg("--venue")
        .arg(name(&binding.venue)?)
        .arg("--environment")
        .arg(name(&binding.environment)?)
        .arg("--symbol")
        .arg(&binding.contract.identity.instrument)
        .arg("model-build")
        // The Trader may hold signing keys and operator-specific secrets.
        // The worker executable is absolute and needs no inherited environment.
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(cgroup) = &job.policy.builder_cgroup {
        command.env(BUILD_CGROUP_VARIABLE, cgroup);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let memory = job.policy.builder_memory_bytes;
        // Runs in the child between fork and exec: only async-signal-safe
        // system calls.
        unsafe {
            command.pre_exec(move || {
                #[cfg(target_os = "linux")]
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(bytes) = memory {
                    let limit = libc::rlimit {
                        rlim_cur: bytes as libc::rlim_t,
                        rlim_max: bytes as libc::rlim_t,
                    };
                    if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    let mut child = command.spawn().map_err(|e| format!("model build process: {e}"))?;
    let shadow = job.shadow;
    let directory = job.directory.to_owned();
    let expected_dataset = job.dataset_sha256.clone();
    // A process that ends early closes the pipe: its own report says why,
    // and a job this side could not encode is reported with it.
    let sent = match child.stdin.take() {
        None => {
            drop(dataset);
            Err("model build process has no input".to_string())
        }
        Some(stdin) => {
            let mut writer = std::io::BufWriter::with_capacity(1 << 20, stdin);
            let own_orders = job.own_orders.take();
            handoff::write_frame(&mut writer, &job)
                .and_then(|()| handoff::write_own_orders(&mut writer, own_orders))
                .and_then(|()| handoff::write_dataset(&mut writer, dataset))
                .and_then(|()| writer.flush().map_err(|e| e.to_string()))
        }
    };
    drop(job);
    // The window's copy of the job is released; what the allocator keeps of
    // it would otherwise stay resident beside the build for its duration.
    return_freed_memory();
    let output = child
        .wait_with_output()
        .map_err(|e| format!("model build process: {e}"))?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        let said = said.trim();
        // The stage record of a build that did not finish (`build_stage`):
        // where it was, and how far its memory had grown, when it ended.
        // Kept whole in this service's log; the answer carries only a tail.
        for line in said.lines().filter(|line| line.starts_with("build-stage")) {
            eprintln!("model build: {line}");
        }
        let tail = said
            .char_indices()
            .rev()
            .nth(1999)
            .map_or(said, |(index, _)| &said[index..]);
        #[cfg(unix)]
        let ended = {
            use std::os::unix::process::ExitStatusExt;
            match output.status.signal() {
                Some(signal) => format!("killed by signal {signal}"),
                None => format!("{}", output.status),
            }
        };
        #[cfg(not(unix))]
        let ended = format!("{}", output.status);
        let sent = sent.err().map_or(String::new(), |e| format!(" (job not fully sent: {e})"));
        return Err(if tail.is_empty() {
            format!("model build process {ended}{sent}")
        } else {
            format!("model build process {ended}{sent}: {tail}")
        });
    }
    // A finished build's stage record goes to the service log as well: its
    // per-stage time and memory are the evidence for the host budget.
    for line in String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.starts_with("build-stage {"))
    {
        eprintln!("model build: {line}");
    }
    sent?;
    let outcome: BuildOutcome = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("model build process answer: {e}"))?;
    load_candidate(&directory, outcome, &expected_dataset, shadow, state)
}

fn load_candidate(directory: &Path, outcome: BuildOutcome, expected_dataset: &str, shadow: bool, state: &State) -> Result<Candidate> {
    // The staged file is the release. It crossed a process boundary, so it
    // is read, identified and checked here as any release file is; this is
    // the fit thread, not the single writer.
    if outcome.dataset_sha256 != expected_dataset {
        return Err("build result identifies a different training cut".into());
    }
    if mm_core::journal::parse_hex(&outcome.artifact_hash).is_none()
        || outcome.staged != directory.join(format!("{STAGED_PREFIX}{}.json", outcome.artifact_hash))
    {
        return Err("build result has an invalid staged release identity".into());
    }
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&outcome.staged).map_err(|e| format!("{}: {e}", outcome.staged.display()))?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    let limit = crate::daemon::MAXIMUM_RELEASE_FILE_BYTES;
    if !metadata.is_file() || metadata.len() > limit {
        return Err("built release must be a bounded regular file".into());
    }
    use std::io::Read;
    let mut bounded = file.take(limit + 1);
    let release: ModelRelease = serde_json::from_reader(std::io::BufReader::new(&mut bounded))
        .map_err(|e| format!("{}: {e}", outcome.staged.display()))?;
    if bounded.limit() == 0 {
        return Err("built release exceeds the release file bound".into());
    }
    let release = if shadow {
        mm_core::contracts::CheckedRelease::validated(release)?
    } else {
        mm_core::contracts::CheckedRelease::admitted(release)?
    };
    if release.prior_evidence_hash != outcome.dataset_sha256 || release.program.calibration_version != outcome.calibration_version {
        return Err("staged release training identity differs from build result".into());
    }
    if release.artifact_hash != outcome.artifact_hash {
        return Err("staged release is not the one the build process reported".into());
    }
    // What the installation would otherwise compute on the single writer:
    // the artifact's identity and its embedded journal encoding.
    release.artifact.identity()?;
    release.artifact.prepare_wire()?;
    let diagnostic_only = !release.is_admitted();
    Ok(Candidate {
        release,
        staged: outcome.staged,
        calibration_version: outcome.calibration_version,
        dataset_sha256: outcome.dataset_sha256,
        watermark: state.sequence,
        account: account_fingerprint(state)?,
        diagnostic_only,
        stages: outcome.stages,
    })
}

#[allow(clippy::too_many_arguments)]
fn fit_window(policy: &Policy, binding: &Binding, state: &State, generations: Vec<Arc<Assembler>>,
    upgrade: bool, core_wal: &Path, maximum_record_bytes: usize, cut: (u64, [u8; 32]),
    own_progress: &mut crate::action_evidence::ExportProgress, shadow: bool, directory: &Path,
) -> Result<Candidate> {
    let own_orders = own_evidence_at(policy, binding, core_wal, maximum_record_bytes, cut, own_progress)?;
    fit_frozen_window(policy, binding, state, generations, upgrade, own_orders, shadow, directory)
}

fn own_evidence_at(policy: &Policy, binding: &Binding, core_wal: &Path, maximum_record_bytes: usize,
    cut: (u64, [u8; 32]), own_progress: &mut crate::action_evidence::ExportProgress,
) -> Result<Option<crate::action_evidence::Dataset>> {
    // Own-order evidence through the same
    // journal cut as the seed state,
    // continued from where the previous
    // build's export stopped: only the
    // records since are replayed. An
    // instance that has sent nothing has
    // none, and the build says so.
    let own_orders = match &policy.own_orders {
        Some(own) => {
            if own_progress.cut() != Some((cut.0, cut.1, own.maturity_ns))
                && let Some(checkpoint) = &own.checkpoint_directory
            {
                let identity = mm_core::joint::controller::fingerprint(binding)?;
                if let Some(saved) = evidence_checkpoint::read(checkpoint, &identity)?
                    && let Some((sequence, hash, maturity)) = saved.cut()
                    && maturity == own.maturity_ns && sequence <= cut.0
                    && own_progress.cut().is_none_or(|(previous, _, _)| previous < sequence)
                {
                    if sequence == cut.0 && hash != cut.1 { return Err("own evidence cut mismatch".into()); }
                    *own_progress = saved;
                }
            }
            let evidence =
                crate::action_evidence::export_from(
                    core_wal,
                    maximum_record_bytes,
                    cut.0,
                    cut.1,
                    own.maturity_ns,
                    own.command_capacity(),
                    own_progress,
                    |_, _, _, _| Ok(()),
                )?;
            (!evidence.observations.is_empty()).then_some(evidence)
        }
        None => None,
    };
    Ok(own_orders)
}

fn fit_frozen_window(policy: &Policy, binding: &Binding, state: &State, generations: Vec<Arc<Assembler>>,
    upgrade: bool, own_orders: Option<crate::action_evidence::Dataset>, shadow: bool, directory: &Path,
) -> Result<Candidate> {
    let mut g = generator(policy, binding, state)?;
    let spec = training_spec(&g)?;
    let dataset = window_dataset(
        &generations,
        &binding.contract.identity.instrument,
        (spec.prior_time, spec.initial),
    )?;
    drop(generations);
    if mm_core::joint::controller::fingerprint(&dataset.spec.features)?
        != mm_core::joint::controller::fingerprint(&g.features())?
    {
        return Err("evidence window was collected under other features".into());
    }
    // The regime rates are estimated from the window inside the mandate's
    // bounds (its rates are the permitted support and upper bounds), and
    // adopted only where they improve the training and the held-out part:
    // a first model starts the estimate at those bounds, a rebuild of a
    // misfit model at the installed rates.
    if !upgrade && g.regime_rate_bounds.is_empty() && !g.regime_rates.is_empty() {
        g.regime_rate_bounds = g.regime_rates.clone();
    }
    if upgrade {
        let artifact = state.continuous.as_ref()
            .ok_or("a model rebuild requires an installed model")?;
        if let Some((current, bounds)) =
            installed_regime_rates(policy, &artifact.model)?
        {
            g.regime_rates = current;
            g.regime_rate_bounds = bounds;
        }
    }
    // The window is checked and identified
    // here, once; the build process gets
    // it without the raw payloads.
    let mut dataset = dataset;
    let dataset_sha256 =
        crate::release_calibration::prepare_live_window(&dataset)?;
    dataset.wire_payloads.clear();
    // Calibration and the solve run in
    // their own process: this thread
    // streams the job and loads the
    // staged release.
    build_in_process(
        binding,
        BuildJobRef {
            policy,
            generator: &g,
            shadow,
            directory,
            own_orders,
            dataset_sha256,
        },
        dataset,
        state,
    )
}

/// The evidence window: closed, immutable generations and the one being
/// filled. A generation is closed (its open sequence ends there) when it is
/// full or when a fit is cut, and the collector then only shares it: the fit
/// thread reads the closed generations itself while collection continues in
/// a new one. Closed generations are kept, newest first, while their
/// retained wire bytes fit the rotation's budget (always at least one): one
/// capacity when a generation filled, as before, and two when a fit was cut,
/// so that the cut does not discard the full generation the fit is about to
/// read. Retained wire bytes are therefore bounded by three capacities, and
/// the only artificial sequence boundaries are one per generation and one
/// per fit.
#[derive(Serialize, Deserialize, Default)]
struct Window {
    closed: Vec<Arc<Assembler>>,
    current: Option<Assembler>,
}
impl Window {
    /// Closes the generation being filled and starts the next under the same
    /// observation contract.
    fn rotate(&mut self, reason: &str, capacity: usize, budget: usize, receipt_budget: usize) -> Result<()> {
        let Some(mut full) = self.current.take() else {
            return Ok(());
        };
        let spec = full.spec().clone();
        full.end(reason);
        self.closed.push(Arc::new(full));
        let mut kept = 0usize;
        let mut receipts = 0usize;
        let mut first = self.closed.len();
        while first > 0 {
            let bytes = self.closed[first - 1].wire_bytes();
            let count = self.closed[first - 1].receipt_count();
            if first < self.closed.len() && (kept.saturating_add(bytes) > budget || receipts.saturating_add(count) > receipt_budget) {
                break;
            }
            receipts = receipts.saturating_add(count);
            kept = kept.saturating_add(bytes);
            first -= 1;
        }
        self.closed.drain(..first);
        self.current = Some(Assembler::with_capacity(spec, capacity)?);
        Ok(())
    }
    fn records(&self) -> u64 {
        self.closed.iter().map(|g| g.records()).sum::<u64>()
            + self.current.as_ref().map_or(0, Assembler::records)
    }
    fn aggressor_events(&self) -> [u64; 2] {
        let mut total = [0u64; 2];
        for assembler in self.closed.iter().map(Arc::as_ref).chain(&self.current) {
            for (sum, n) in total.iter_mut().zip(assembler.aggressor_events()) {
                *sum += n;
            }
        }
        total
    }
    /// Why batches ended a sequence instead of extending it, by reason: the
    /// most frequent ones only, so the status stays bounded.
    fn breaks(&self) -> std::collections::BTreeMap<String, u64> {
        let mut all: std::collections::BTreeMap<String, u64> = Default::default();
        for assembler in self.closed.iter().map(Arc::as_ref).chain(&self.current) {
            for (reason, n) in assembler.breaks() {
                *all.entry(reason.clone()).or_default() += n;
            }
        }
        let mut ranked: Vec<_> = all.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(16);
        ranked.into_iter().collect()
    }
    fn wire_bytes(&self) -> u64 {
        (self.closed.iter().map(|g| g.wire_bytes()).sum::<usize>()
            + self.current.as_ref().map_or(0, Assembler::wire_bytes)) as u64
    }
}
/// The dataset of closed generations, oldest first, under the prior of the
/// model about to be built. Runs on the fit thread.
fn window_dataset(
    generations: &[Arc<Assembler>],
    symbol: &str,
    prior: (f64, mm_core::joint::qvi::State),
) -> Result<Dataset> {
    Assembler::window_dataset(generations, symbol, prior, vec![
                "live public window of this service's own committed batches; not verified against a live venue as an order outcome".into(),
                "model clock is integer receipt time minus the fixed spec.time_origin_ns; freshness and coverage are checked at application time".into(),
                "every record is conditioned on the release's initial flow; own-order flows need the Core WAL's decisions".into(),
    ])
}

/// A gap `PublicCursor::rebase_origin` gives a new history origin: the
/// stream is live again at a known position.
pub(crate) fn resumed_gap(source: &mm_core::input::PublicCursor) -> bool {
    matches!(
        source.gap,
        Some(
            mm_core::input::PublicGap::ConnectionChanged
                | mm_core::input::PublicGap::AggregateTradeGap
                | mm_core::input::PublicGap::LateHistorical
        )
    )
}

fn state_has_gap(state: &State) -> bool {
    state
        .public_sources
        .values()
        .any(|source| source.identified_gap())
}

/// Hands the allocator's free memory back to the operating system. A
/// process that has just released a large allocation (a build job, a fitted
/// window) otherwise keeps it resident: freed, but counted against the same
/// memory limit as what runs next.
pub(crate) fn return_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // Only frees what is already unused.
    unsafe {
        libc::malloc_trim(0);
    }
}
fn lower_priority() {
    // Fitting and assembly never compete with the single writer for a core
    // at equal priority. Linux applies the nice value to the calling thread.
    #[cfg(target_os = "linux")]
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, 19);
        // With two or more processors the learning threads (collector, fit,
        // score) are confined to the last one this process may use. The
        // single writer and the ingress threads keep every processor, so the
        // first is never occupied by a fit; on the last they outrank it by
        // the nice value above. This bounds processor contention only: the
        // fit's memory is still this process's memory.
        let mut allowed: libc::cpu_set_t = std::mem::zeroed();
        let size = std::mem::size_of::<libc::cpu_set_t>();
        if libc::sched_getaffinity(0, size, &mut allowed) == 0 {
            let processors: Vec<usize> = (0..libc::CPU_SETSIZE as usize)
                .filter(|cpu| libc::CPU_ISSET(*cpu, &allowed))
                .collect();
            if let (true, Some(last)) = (processors.len() >= 2, processors.last()) {
                let mut only: libc::cpu_set_t = std::mem::zeroed();
                libc::CPU_SET(*last, &mut only);
                libc::sched_setaffinity(0, size, &only);
            }
        }
    }
}

/// The regime transition rates of the installed generator and the mandate's
/// bounds for them: where a rebuild's estimate starts and what it may not
/// exceed (`Generator::regime_rate_bounds`). The mandate's positive edges
/// and rates are the permitted support and upper bounds. None when the
/// mandate declares no regimes.
fn installed_regime_rates(
    policy: &Policy,
    model: &mm_core::joint::belief_qvi::Model,
) -> Result<Option<(Vec<Vec<f64>>, Vec<Vec<f64>>)>> {
    let Some(bounds) = policy.mandate.get("regime_rates") else { return Ok(None) };
    let bounds: Vec<Vec<f64>> = serde_json::from_value(bounds.clone()).map_err(|e| e.to_string())?;
    if bounds.is_empty() { return Ok(None); }
    let mut flows = model.modes.iter().flat_map(|mode| &mode.flows);
    let first = flows.next().ok_or("installed regime generator has no flow")?;
    let mut rates = Vec::new();
    for (i, row) in first.hidden_rates.iter().enumerate() {
        let mut values = Vec::new();
        for (j, field) in row.iter().enumerate() {
            let upper = bounds.get(i).and_then(|r| r.get(j)).ok_or("incompatible regime support")?;
            if !field.nonlinear.is_empty() || field.coefficients.iter().any(|&v| v != 0.0)
                || !(0.0..=*upper).contains(&field.intercept) {
                return Err("installed regime rate outside declared constant-rate support".into());
            }
            values.push(field.intercept);
        }
        rates.push(values);
    }
    if rates.len() != bounds.len() || rates.iter().zip(&bounds).any(|(a,b)| a.len()!=b.len()) {
        return Err("regime support dimension changed".into());
    }
    // A single generator is copied across modes by the release builder.
    let source = mm_core::joint::controller::fingerprint(&first.hidden_rates)?;
    for flow in flows {
        if mm_core::joint::controller::fingerprint(&flow.hidden_rates)? != source {
            return Err("installed regime rates differ between flows".into());
        }
    }
    Ok(Some((rates, bounds)))
}

/// The collector's own state: the window and what it has taken into it.
#[derive(Serialize, Deserialize, Default)]
struct Collection {
    window: Window,
    refusal: Option<String>,
    collected: u64,
    last_receive_ns: u64,
    /// The installed model's physical Hawkes law scored on the stream as it
    /// arrives (`joint::online`): the artifact it belongs to, the filter,
    /// and the sequence the last observation was in.
    online: Option<Online>,
    /// Statistics a previous run of this instance left in its status file,
    /// continued if the installed model is still the same law.
    saved_online: Option<mm_core::joint::online::OnlineStats>,
}
#[derive(Serialize, Deserialize)]
struct Online {
    #[serde(skip)]
    law: Option<mm_core::joint::shared::Shared<mm_core::joint::hawkes::Parameters>>,
    #[serde(skip)]
    learner_law: Option<mm_core::joint::shared::Shared<mm_core::joint::hawkes::Parameters>>,
    // The artifact pointer is rebound from the authenticated Core cut.
    #[serde(skip)]
    artifact: Option<Arc<mm_core::joint::qvi_runtime::Artifact>>,
    artifact_sha256: String,
    filter: mm_core::joint::online::OnlineFilter,
    ordinal: Option<u64>,
    /// The first failure, kept for the status: the filter stops there.
    failure: Option<String>,
}
/// The clock the online statistics are on: the venue's own event time of
/// the trade and depth messages, as in the physical-time fit.
const ONLINE_CLOCK: &str = "exchange-event-time";
impl Collection {
    /// Scores the record the window has just accepted under the installed
    /// model's law. A new sequence, a new window generation, a record
    /// without an exchange time or a change of model ends the covered
    /// interval; the model's own statistics start with its installation.
    fn score(&mut self, state: &State, record: crate::training_export::AcceptedRecord, watermark: u64) {
        let Some(artifact) = &state.continuous else {
            self.online = None;
            return;
        };
        if !self
            .online
            .as_ref()
            .is_some_and(|online| online.artifact.as_ref().is_some_and(|old| Arc::ptr_eq(old, artifact)))
        {
            self.online = artifact.model.physical_hawkes_shared().and_then(|law| {
                let saved = self.saved_online.take();
                let filter = match saved {
                    Some(saved) => mm_core::joint::online::OnlineFilter::resume(law, ONLINE_CLOCK, saved)
                        .ok()
                        .flatten(),
                    None => None,
                };
                let filter = match filter {
                    Some(filter) => filter,
                    None => mm_core::joint::online::OnlineFilter::new(law, ONLINE_CLOCK).ok()?,
                };
                let mut filter = filter;
                if filter.stats.estimator.is_none() {
                    filter.enable_learning(law);
                }
                Some(Online {
                    law: Some(law.clone()),
                    learner_law: Some(law.clone()),
                    artifact: Some(Arc::clone(artifact)),
                    artifact_sha256: artifact.identity().ok()?.0,
                    filter,
                    ordinal: None,
                    failure: None,
                })
            });
        }
        let Some(online) = &mut self.online else { return };
        if online.failure.is_some() {
            return;
        }
        let Some(law) = online.law.as_ref().cloned() else { return };
        if online.ordinal != Some(record.ordinal) {
            online.filter.interrupt();
            online.ordinal = Some(record.ordinal);
        }
        let Some(time) = record.exchange_time else {
            online.filter.interrupt();
            return;
        };
        // Channels by what they consume: a buy aggressor takes the ask.
        let mut events = Vec::with_capacity(2);
        for (side, kind) in [
            (0, mm_core::joint::hawkes::EventKind::ConsumeAsk),
            (1, mm_core::joint::hawkes::EventKind::ConsumeBid),
        ] {
            if let Some(lots) = record.trades[side]
                && let Some(channel) = law.channels.iter().position(|c| c.kind == kind)
            {
                events.push((channel, lots));
            }
        }
        let covariates = record.imbalance.map(|x| [x]);
        let previous_time = online.filter.stats.time;
        let learning_memory = online.filter.current_memory().cloned();
        let learning_dt = previous_time
            .filter(|previous| time > *previous)
            .map(|previous| time - previous)
            .unwrap_or(0.0);
        let scoring_parameters = law.clone();
        if let (Some(memory), Some(features)) = (
            learning_memory.as_ref(),
            online.filter.current_features().map(ToOwned::to_owned),
        ) {
            if let Err(reason) = online.filter.learn_step_with_memory(
                &mut *online
                    .learner_law
                    .as_mut()
                    .expect("online learner law bound"),
                memory,
                &features,
                learning_dt,
                &events,
            ) {
                online.failure = Some(reason);
                return;
            }
        }
        if let Err(reason) = online.filter.observe(
            &scoring_parameters,
            time,
            &events,
            covariates.as_ref().map(|values| values.as_slice()),
            watermark,
        ) {
            online.failure = Some(reason);
        }
    }
}
impl Collection {
    /// Takes one committed batch, with the Core state it left, into the
    /// window. Records received while an own order is live, and private
    /// records, are conditioned on flows only the Core WAL's decisions name:
    /// they end the sequence and are not part of the public window (as in
    /// the offline export).
    fn consume(&mut self, policy: &Policy, binding: &Binding, batch: &TappedBatch, raw: Option<&[u8]>) {
        let state = &batch.applied_state;
        if state.orders.values().any(|o| !o.order.terminal)
            || batch.frame.source.starts_with("private/")
        {
            if let Some(current) = &mut self.window.current {
                current.end("own_order_flow");
            }
            return;
        }
        if self.window.current.is_none() {
            // The window's observation contract is the mandate's;
            // its prior is provisional until a fit names the seed.
            match generator(policy, binding, state).and_then(|g| training_spec(&g)) {
                Ok(spec) => match Assembler::with_capacity(spec, policy.window_wire_bytes) {
                    Ok(assembler) => {
                        self.window.current = Some(assembler);
                        self.refusal = None;
                    }
                    Err(reason) => self.refusal = Some(reason),
                },
                Err(reason) => self.refusal = Some(reason),
            }
        }
        // The dataset's clock is the receive time, as in the replayed
        // export (`training_export`): a record's model time is its
        // own receipt, not the later instant the kernel applied it.
        let receive_ns = batch.frame.receive_ns;
        let mut scored = None;
        if let Some(current) = &mut self.window.current {
            if receive_ns < self.last_receive_ns {
                current.end("receive_clock_regressed");
            }
            let before = current.records();
            let pushed = if current.receipt_count() >= policy.receipt_capacity() {
                Err(crate::training_export::WIRE_CAPACITY_EXCEEDED.to_string())
            } else {
                current.push(state, batch, batch.apply_ns, raw)
            };
            match pushed {
                Ok(()) => {
                    let accepted = current.records() - before;
                    self.collected = self.collected.saturating_add(accepted);
                    if accepted > 0 {
                        scored = current.last_accepted();
                    }
                }
                Err(reason) if reason == crate::training_export::WIRE_CAPACITY_EXCEEDED => {
                    // The generation is full: close it, start the
                    // next, and give it the batch that did not fit,
                    // which the full one refused before taking it.
                    match self.window.rotate(
                        "window_generation_full",
                        policy.window_wire_bytes,
                        policy.window_wire_bytes,
                        policy.receipt_capacity(),
                    ) {
                        Err(reason) => self.refusal = Some(reason),
                        Ok(()) => {
                            if let Some(next) = &mut self.window.current {
                                match next.push(state, batch, batch.apply_ns, raw) {
                                    Ok(()) => {
                                        self.collected = self.collected.saturating_add(next.records());
                                        // A new generation: its ordinals
                                        // start over, so the covered
                                        // interval ends here.
                                        if let Some(online) = &mut self.online {
                                            online.ordinal = None;
                                        }
                                        if next.records() > 0 {
                                            scored = next.last_accepted();
                                        }
                                    }
                                    // A single packet larger than a
                                    // whole generation is not a record.
                                    Err(reason) => next.end(&format!("rejected batch: {reason}")),
                                }
                            }
                        }
                    }
                }
                // The batch's own evidence identity is bad: it ends
                // the sequence and is not a record.
                Err(reason) => current.end(&format!("rejected batch: {reason}")),
            }
        }
        self.last_receive_ns = receive_ns;
        if let Some(record) = scored {
            self.score(state, record, batch.record_sequence);
        }
    }
}

/// Consume each authenticated WAL record in order. Keep only the state of the
/// latest validated prefix between read attempts. A lag can span arbitrarily
/// many records without retaining a full State per missed observation.
fn recover_batches(
    core_wal: &Path,
    maximum_record_bytes: usize,
    schema: &mm_core::observation::Schema,
    state: &State,
    after: (u64, [u8; 32]),
    through: u64,
    mut consume: impl FnMut(&TappedBatch),
) -> Result<()> {
    const ATTEMPTS: usize = 50;
    const PAUSE: std::time::Duration = std::time::Duration::from_millis(20);
    let mut resume_state = state.clone();
    let mut cut = after;
    for attempt in 1..=ATTEMPTS {
        let mut progress = None;
        let result = Engine::inspect_history_after_hashed(
            core_wal, maximum_record_bytes, resume_state, cut, through,
            |sequence, hash, before, event, current| {
                if let Event::EvidenceApplied { frame, applied_ns, .. } = event
                    && let Some(batch) = TappedBatch::from_history(
                        schema, before, frame, *applied_ns, current, (sequence, hash),
                    )?
                {
                    consume(&batch);
                }
                progress = Some((sequence, hash));
                Ok(())
            },
        );
        match result {
            Ok(_) => return Ok(()),
            Err(reason) if attempt == ATTEMPTS => return Err(reason),
            Err(_) => {
                // Reconstruct the exact last consumed prefix only on a failed read.
                // No observation is scored again while recovering its replay state.
                resume_state = if let Some((sequence, hash)) = progress {
                    let (resumed, actual) = Engine::inspect_history_after(
                        core_wal, maximum_record_bytes, state.clone(), after, sequence,
                        |_, _, _, _| Ok(()),
                    )?;
                    if actual != hash { return Err("worker replay prefix changed".into()); }
                    cut = (sequence, hash);
                    resumed
                } else if cut == after {
                    state.clone()
                } else {
                    let (resumed, hash) = Engine::inspect_history_after(
                        core_wal, maximum_record_bytes, state.clone(), after, cut.0,
                        |_, _, _, _| Ok(()),
                    )?;
                    if hash != cut.1 { return Err("worker replay prefix changed".into()); }
                    resumed
                };
                std::thread::sleep(PAUSE);
            }
        }
    }
    unreachable!()
}

#[allow(clippy::too_many_arguments)]
fn collect(
    policy: Policy,
    binding: Binding,
    saved_online: Option<mm_core::joint::online::OnlineStats>,
    directory: PathBuf,
    core_wal: PathBuf,
    maximum_record_bytes: usize,
    shadow: bool,
    items: Receiver<Item>,
    reports: std::sync::mpsc::Sender<Report>,
    pending_observations: Arc<AtomicUsize>,
) {
    lower_priority();
    let mut c = Collection {
        window: Window {
            closed: Vec::new(),
            current: None,
        },
        refusal: None,
        collected: 0,
        last_receive_ns: 0,
        online: None,
        saved_online,
    };
    // Where the committed journal continues from the last batch seen, and
    // the observation schema a batch rebuilt from it is read under.
    let mut anchor: Option<(Box<State>, u64, [u8; 32])> = None;
    let schema = policy.schema();
    let mut recovered = 0u64;
    // What the own-order evidence export has replayed so far, kept between
    // fits (one fit runs at a time).
    let own_progress = Arc::new(std::sync::Mutex::new(
        crate::action_evidence::ExportProgress::default(),
    ));
    let mut fit: Option<std::thread::JoinHandle<()>> = None;
    let mut since_report = 0u64;
    let mut reported: Option<String> = None;
    let contract = learner::identity(&policy, &binding);
    loop {
        let item = if let Some(directory) = &policy.learner_directory {
            match items.recv_timeout(std::time::Duration::from_secs(1)) {
                Ok(item) => item,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    match contract.as_ref().map_err(Clone::clone).and_then(|id| learner::progress(directory,id)) {
                        Ok(Some(progress)) => { if reports.send(Report::Progress(progress)).is_err() { break; } }
                        Ok(None) => {},
                        Err(reason) => { if reports.send(Report::LearnerUnavailable(reason)).is_err() { break; } }
                    }
                    continue;
                }
            }
        } else {
            match items.recv() { Ok(item) => item, Err(_) => break }
        };
        if matches!(item, Item::Batch { .. }) {
            pending_observations.fetch_sub(1, Ordering::Relaxed);
        }
        match item {
            Item::Batch {
                batch,
                raw,
                resume,
            } => {
                if resume {
                    // The service could not hand over one or more batches
                    // before this one: this thread was behind, the market
                    // data was not missing. They are in the committed
                    // journal, and are rebuilt from it in order.
                    let missed = match (&anchor, &schema) {
                        (Some((state, sequence, hash)), Ok(schema)) => recover_batches(
                            &core_wal,
                            maximum_record_bytes,
                            schema,
                            state,
                            (*sequence, *hash),
                            batch.record_sequence.saturating_sub(1),
                            |missed| {
                                c.consume(&policy, &binding, missed, None);
                                recovered = recovered.saturating_add(1);
                            },
                        ),
                        (None, _) => Err("no earlier batch to continue the journal from".into()),
                        (_, Err(reason)) => Err(reason.clone()),
                    };
                    match missed {
                        Ok(()) => {}
                        // Evidence this thread cannot read back is a break of
                        // the sequence, named as its own lag and never as a
                        // source gap.
                        Err(reason) => {
                            if let Some(current) = &mut c.window.current {
                                current.end(&format!("worker_lag_unrecovered: {reason}"));
                            }
                        }
                    }
                }
                c.consume(&policy, &binding, &batch, raw.as_deref());
                anchor = Some((batch.applied_state, batch.wal_sequence, batch.chain_hash));
                since_report += 1;
            }
            Item::Score(job) => {
                if fit.as_ref().is_some_and(|handle| !handle.is_finished()) {
                    let _ = reports.send(Report::ScoreFailed("a model job is already running".into()));
                    continue;
                }
                let sender = reports.clone();
                let external = policy.learner_directory.clone().map(|learner| (learner, directory.clone(), contract.clone()));
                let spawned = std::thread::Builder::new()
                    .name("model-score".into())
                    .spawn(move || {
                        lower_priority();
                        let ScoreJob {
                            external_state,
                            mut refilter,
                            cut,
                            records,
                            core_wal,
                            maximum_record_bytes,
                        } = *job;
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                            || -> Result<()> {
                                if let Some((learner, trader, contract)) = external {
                                    return learner::scoring::request(&learner, &trader, &contract?, shadow,
                                        cut.ok_or("missing challenger cut")?, *external_state.ok_or("missing challenger context")?, &mut refilter);
                                }
                                if let Some(cut) = cut {
                                    Engine::refilter_through(
                                        &core_wal,
                                        maximum_record_bytes,
                                        cut,
                                        &mut refilter,
                                    )?;
                                }
                                for (sequence, before, event, after) in &records {
                                    refilter.visit(*sequence, before, event, after)?;
                                }
                                Ok(())
                            },
                        ))
                        .unwrap_or_else(|_| Err("candidate refilter panicked".into()));
                        let _ = sender.send(match result {
                            Ok(()) => Report::Scored(Box::new(refilter)),
                            Err(reason) => Report::ScoreFailed(reason),
                        });
                    });
                match spawned {
                    Ok(handle) => fit = Some(handle),
                    Err(e) => {
                        let _ = reports.send(Report::ScoreFailed(e.to_string()));
                    }
                }
            }
            Item::Fit(state, cut, rate_trial) => {
                if fit.as_ref().is_some_and(|handle| !handle.is_finished()) {
                    let _ = reports.send(Report::FitFailed("a fit is already running".into()));
                    continue;
                }
                // The collector only cuts the window: it closes the generation
                // being filled and shares the closed ones. The seed, the copy
                // of the window under the seed's prior and its validation are
                // the fit thread's work, so batches keep being consumed.
                let shared = c
                    .window
                    .rotate(
                        "fit_cut",
                        policy.window_wire_bytes,
                        policy.window_wire_bytes.saturating_mul(2),
                        policy.receipt_capacity().saturating_mul(2),
                    )
                    .map(|()| c.window.closed.clone());
                match shared {
                    Err(reason) => {
                        let _ = reports.send(Report::FitFailed(reason));
                    }
                    Ok(generations) => {
                        let (policy, sender) = (policy.clone(), reports.clone());
                        let binding = binding.clone();
                        let directory = directory.clone();
                        let (core_wal, maximum_record_bytes) = (core_wal.clone(), maximum_record_bytes);
                        let own_progress = Arc::clone(&own_progress);
                        let spawned = std::thread::Builder::new()
                            .name("model-fit".into())
                            .spawn(move || {
                                lower_priority();
                                let result = std::panic::catch_unwind(
                                    std::panic::AssertUnwindSafe(|| {
                                        if let Some(learner) = &policy.learner_directory {
                                            return learner::request(&policy, &binding, learner, &directory,
                                                &state, cut, rate_trial.is_some(), shadow);
                                        }
                                        let mut progress = own_progress.lock()
                                            .map_err(|_| "own-order export state was poisoned")?;
                                        fit_window(&policy, &binding, &state, generations, rate_trial.is_some(),
                                            &core_wal, maximum_record_bytes, cut, &mut progress, shadow, &directory)

                                    }),
                                )
                                .unwrap_or_else(|_| Err("model fit panicked".into()));
                                let _ = sender.send(match result {
                                    Ok(candidate) => Report::Candidate {
                                        candidate: Box::new(candidate),
                                        upgrade_epoch: rate_trial.map(|_| state.model_epoch),
                                    },
                                    Err(reason) => Report::FitFailed(reason),
                                });
                            });
                        match spawned {
                            Ok(handle) => fit = Some(handle),
                            Err(e) => {
                                let _ = reports.send(Report::FitFailed(e.to_string()));
                            }
                        }
                    }
                }
            }
        }
        if since_report >= 256 || c.refusal != reported {
            since_report = 0;
            reported = c.refusal.clone();
            if reports
                .send(Report::Progress(Progress {
                    collected: c.collected,
                    records: c.window.records(),
                    wire_bytes: c.window.wire_bytes(),
                    breaks: c.window.breaks(),
                    refusal: c.refusal.clone(),
                    recovered,
                    aggressor_events: c.window.aggressor_events(),
                    online: c.online.as_ref().map(|online| online.filter.stats.clone()),
                    online_failure: c.online.as_ref().and_then(|online| online.failure.clone()),
                }))
                .is_err()
            {
                return;
            }
        }
    }
}

/// Reference level and accumulated shortfall of the active model's log
/// predictive score (`State::continuous_likelihood`).
struct Monitor {
    artifact_hash: String,
    /// (evidence records, cumulative log score) at the first reading.
    origin: (u64, f64),
    last: (u64, f64),
    reference: Option<f64>,
    cusum: f64,
}
enum Upgrade {
    Idle,
    /// A candidate is being fitted; the journal record and evidence count
    /// its seed followed.
    Fitting { seed_record: u64, seed_batches: u64 },
    /// Fitted; waiting for records it has not seen.
    Waiting {
        candidate: Box<Candidate>,
        seed_record: u64,
        seed_batches: u64,
    },
    /// Its refilter and prequential scores are being computed.
    Scoring { candidate: Box<Candidate> },
}

/// Only the latest diagnostic snapshot is pending; the worker never holds
/// the mailbox lock while encoding or touching the filesystem.
struct StatusWriter {
    pending: Arc<std::sync::Mutex<Option<Arc<Status>>>>,
    wake: Option<SyncSender<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
    latest: Option<Arc<Status>>,
}
impl StatusWriter {
    fn open(directory: &Path) -> Result<Self> {
        let path = directory.join("model_lifecycle.json");
        let temporary = directory.join("model_lifecycle.json.new");
        let pending = Arc::new(std::sync::Mutex::new(None::<Arc<Status>>));
        let mailbox = Arc::clone(&pending);
        let (wake, rx) = sync_channel::<()>(1);
        let worker = std::thread::Builder::new().name("model-status".into()).spawn(move || {
            let mut retry = None;
            loop {
                let closed = if retry.is_some() {
                    matches!(rx.recv_timeout(std::time::Duration::from_secs(1)),
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected))
                } else { rx.recv().is_err() };
                let next = mailbox.lock().unwrap().take().or(retry.take());
                if let Some(status) = next {
                    let saved = serde_json::to_vec_pretty(&status).ok().is_some_and(|bytes|
                        std::fs::write(&temporary, bytes).and_then(|()| std::fs::rename(&temporary, &path)).is_ok());
                    if !saved { retry = Some(status); }
                }
                if closed { break; }
            }
        }).map_err(|e| e.to_string())?;
        Ok(Self { pending, wake: Some(wake), worker: Some(worker), latest: None })
    }
    fn publish(&mut self, status: &Status) {
        if self.latest.as_deref() == Some(status) { return; }
        let next = Arc::new(status.clone());
        self.latest = Some(Arc::clone(&next));
        *self.pending.lock().unwrap() = Some(next);
        let _ = self.wake.as_ref().unwrap().try_send(());
    }
}
impl Drop for StatusWriter {
    fn drop(&mut self) {
        drop(self.wake.take());
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

pub struct Lifecycle {
    policy: Policy,
    directory: PathBuf,
    core_wal: PathBuf,
    maximum_record_bytes: usize,
    monitor: Option<Monitor>,
    upgrade: Upgrade,
    shadow: bool,
    items: SyncSender<Item>,
    pending_observations: Arc<AtomicUsize>,
    reports: Receiver<Report>,
    status: Status,
    writer: StatusWriter,
    scored: Option<mm_core::engine::Refilter>,
    candidate: Option<Candidate>,
    /// When the candidate awaiting installation was reported, and when the
    /// installed model whose prior has not formed was installed.
    candidate_ready: Option<std::time::Instant>,
    installed_at: Option<std::time::Instant>,
    /// Lifetime accepted records at the last fit request, independent of window rotation.
    fit_records: u64,
    rate_trial: usize,
    /// A batch could not be handed over since the last one that could.
    broken: bool,
}

/// One lifecycle transition, for the run log.
pub struct Note {
    pub phase: Phase,
    pub detail: String,
    pub artifact_hash: Option<String>,
}

fn release_path(directory: &Path, epoch: u64, artifact_hash: &str) -> PathBuf {
    directory.join(format!("release-{epoch:06}-{artifact_hash}.json"))
}

const STAGED_PREFIX: &str = "candidate-";

fn sync_directory(directory: &Path) -> Result<()> {
    std::fs::File::open(directory)
        .and_then(|d| d.sync_all())
        .map_err(|e| format!("{}: {e}", directory.display()))
}

/// Writes `release` durably under its candidate name, on the fit thread: the
/// encoding is streamed to the file, never held whole, and the single writer
/// later only renames it (`promote_release`). One fit runs at a time and a
/// fit starts only when no earlier candidate is still awaiting installation,
/// so every other staged file is a refused or abandoned candidate and is
/// removed here.
fn stage_release(directory: &Path, release: &ModelRelease) -> Result<PathBuf> {
    let path = directory.join(format!("{STAGED_PREFIX}{}.json", release.artifact_hash));
    use std::os::unix::fs::OpenOptionsExt;
    let temporary = path.with_extension("json.new");
    let file = std::fs::OpenOptions::new().write(true).create(true).truncate(true)
        .mode(0o640).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&temporary).map_err(|e| format!("{}: {e}", temporary.display()))?;
    let mut writer = std::io::BufWriter::with_capacity(1 << 20, file);
    serde_json::to_writer(&mut writer, release).map_err(|e| e.to_string())?;
    let file = writer.into_inner().map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    std::fs::rename(&temporary, &path).map_err(|e| e.to_string())?;
    sync_directory(directory)?;
    // Keep the previous candidate available until its successor is durable.
    for entry in std::fs::read_dir(directory).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let Some(hash) = name.to_str().and_then(|n| n.strip_prefix(STAGED_PREFIX))
            .and_then(|n| n.strip_suffix(".json")) else { continue };
        if hash != release.artifact_hash && mm_core::journal::parse_hex(hash).is_some() {
            std::fs::remove_file(entry.path()).map_err(|e| e.to_string())?;
        }
    }
    Ok(path)
}

/// Gives a staged release its installed name. The file's content was synced
/// when it was staged; the rename is durable before the kernel journals the
/// installation.
fn promote_release(staged: &Path, path: &Path) -> Result<()> {
    std::fs::rename(staged, path)
        .map_err(|e| format!("{} -> {}: {e}", staged.display(), path.display()))?;
    sync_directory(path.parent().ok_or("release path has no directory")?)
}

impl Lifecycle {
    pub fn start(
        policy: Policy,
        binding: &Binding,
        state_dir: &Path,
        core_wal: &Path,
        maximum_record_bytes: usize,
        shadow: bool,
    ) -> Result<Self> {
        policy.validate()?;
        let directory = policy
            .directory
            .clone()
            .unwrap_or_else(|| state_dir.join("model"));
        std::fs::create_dir_all(&directory).map_err(|e| format!("{}: {e}", directory.display()))?;
        // Keep one FIFO slot available for the sole in-flight fit or score job.
        let (items, queue) = sync_channel(COLLECTOR_QUEUE + 1);
        let pending_observations = Arc::new(AtomicUsize::new(0));
        let (sender, reports) = std::sync::mpsc::channel();
        {
            let (policy, binding) = (policy.clone(), binding.clone());
            let directory = directory.clone();
            // What a previous run of this instance last wrote: continued
            // only for the same law (`OnlineFilter::resume`).
            let saved_online = std::fs::read(state_dir.join("model_lifecycle.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Status>(&bytes).ok())
                .and_then(|status| status.online_statistics);
            let core_wal = core_wal.to_path_buf();
            let pending_observations = Arc::clone(&pending_observations);
            std::thread::Builder::new()
                .name("model-collector".into())
                .spawn(move || {
                    collect(policy, binding, saved_online, directory, core_wal, maximum_record_bytes, shadow, queue, sender, pending_observations)
                })
                .map_err(|e| e.to_string())?;
        }
        let latency_assumption_seconds = policy.execution_latency_seconds;
        let latency_assumption_expires_ns = policy.expires_ns()?;
        Ok(Self {
            policy,
            directory,
            core_wal: core_wal.to_path_buf(),
            maximum_record_bytes,
            monitor: None,
            upgrade: Upgrade::Idle,
            shadow,
            items,
            pending_observations,
            reports,
            status: Status {
                phase: Phase::Bootstrapping,
                latency_assumption_seconds,
                latency_assumption_expires_ns,
                latency_source: "mandate_declared_unidentified".into(),
                epoch: 0,
                artifact_hash: None,
                calibration_version: None,
                evidence_watermark: None,
                window_records: 0,
                collected_records: 0,
                window_wire_bytes: 0,
                window_breaks: Default::default(),
                dropped_batches: 0,
                recovered_batches: 0,
                window_aggressor_events: [0; 2],
                online_statistics: None,
                online_statistics_failure: None,
                fits_started: 0,
                fits_failed: 0,
                last_fit_failure: None,
                fit_running: false,
                refusal: None,
                diagnostic_only: false,
                retired_epochs: 0,
                reference_log_score: None,
                misfit_cusum: 0.0,
                upgrades: 0,
                upgrades_refused: 0,
                last_upgrade: None,
                candidate_wait_ms: None,
                prior_wait_ms: None,
                send_authorized: false,
            },
            writer: StatusWriter::open(state_dir)?,
            scored: None,
            candidate: None,
            candidate_ready: None,
            installed_at: None,
            fit_records: 0,
            rate_trial: 0,
            broken: false,
        })
    }
    pub fn status(&self) -> &Status {
        &self.status
    }
    /// The release this lifecycle built for the model the journal has
    /// installed, if any: a resumed service reads its observation law from
    /// it. A missing or foreign file is not replaced by anything; the epoch
    /// is then retired and rebuilt from evidence.
    pub fn restore(&mut self, engine: &mut Engine, session: &mut Session) -> Result<Option<ModelRelease>> {
        let state = engine.state();
        self.status.epoch = state.model_epoch;
        let Some(artifact) = &state.continuous else {
            return Ok(None);
        };
        let hash = artifact.identity()?.0;
        let path = release_path(&self.directory, state.model_epoch, &hash);
        let release: ModelRelease = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) => {
                self.status.refusal = Some(format!(
                    "installed model {hash} has no stored release ({}: {e})",
                    path.display()
                ));
                return Ok(None);
            }
        };
        if release.artifact_hash != hash {
            return Err(format!("{}: stored release is not the installed model", path.display()));
        }
        let release = if self.shadow {
            mm_core::contracts::CheckedRelease::validated(release)?
        } else {
            mm_core::contracts::CheckedRelease::admitted(release)?
        };
        session.configure_model(engine, &release)?;
        self.status.artifact_hash = Some(hash);
        Ok(Some(release.into_release()))
    }
    /// Whether the window can satisfy what a fit needs in every case: the
    /// physical-time Hawkes fit (run unless the mandate supplies that law)
    /// returns no law with fewer than two training events per aggressor
    /// channel or fewer than eight events in all. A window short of that
    /// cannot yield a model, so no build is started for it; passing this is
    /// not a claim that the fit will succeed. Err says what is short.
    fn fit_possible(&self) -> std::result::Result<(), String> {
        let supplied = self
            .policy
            .mandate
            .get("joint")
            .and_then(|joint| joint.get("physical_hawkes"))
            .is_some_and(|law| !law.is_null());
        let [buys, sells] = self.status.window_aggressor_events;
        if supplied || (buys >= 2 && sells >= 2 && buys + sells >= 8) {
            return Ok(());
        }
        Err(format!(
            "the window holds {buys} buy and {sells} sell exchange-timed aggressor trades; the physical-time Hawkes fit needs at least two of each and eight in all"
        ))
    }
    fn queue_observation(&self, item: Item) -> bool {
        // There is one publisher; the collector only decrements this count.
        if self.pending_observations.load(Ordering::Relaxed) >= COLLECTOR_QUEUE {
            return false;
        }
        self.pending_observations.fetch_add(1, Ordering::Relaxed);
        if self.items.try_send(item).is_ok() {
            return true;
        }
        self.pending_observations.fetch_sub(1, Ordering::Relaxed);
        false
    }
    /// Hands the batches the session committed for `raw` to the collector,
    /// with the Core state they left. Never blocks the single writer: a full
    /// queue drops the batch here, and the next one that is taken tells the
    /// collector to read the missing ones back from the committed journal.
    pub fn observe(&mut self, session: &mut Session, raw: Option<&[u8]>) {
        for batch in session.take_tapped() {
            let item = Item::Batch {
                batch: Box::new(batch),
                raw: raw.map(<[u8]>::to_vec),
                resume: self.broken,
            };
            if self.queue_observation(item) {
                self.broken = false;
            } else {
                self.status.dropped_batches += 1;
                self.broken = true;
            }
        }
    }
    fn phase(&self, state: &State) -> Phase {
        if state.continuous.is_none() {
            return if self.candidate.is_some() {
                Phase::ModelReady
            } else if self.status.retired_epochs > 0 || state.model_epoch > 0 {
                Phase::Recovering
            } else if self.status.window_records == 0 && !self.status.fit_running {
                Phase::Bootstrapping
            } else {
                Phase::Warming
            };
        }
        if state.continuous_state.is_some()
            && state.model_fault.is_none()
            && state.model_unavailable.is_none()
        {
            return if !matches!(self.upgrade, Upgrade::Idle) {
                Phase::Recalibrating
            } else {
                Phase::Active
            };
        }
        if state.model_fault.is_none()
            && state.model_unavailable.is_none()
            && state.retained_continuous.is_none()
        {
            return Phase::ModelReady;
        }
        Phase::Degraded
    }
    /// The installed epoch can no longer be reconstructed: its posterior is
    /// frozen behind a fault, an observation interruption or an outage with
    /// nothing retained. An outage whose retained statistics are intact is
    /// left to the session's own refilter-and-reactivate path.
    fn unrecoverable(state: &State, session: &Session) -> Option<String> {
        state.continuous.as_ref()?;
        if state.continuous_state.is_some() {
            return None;
        }
        if let Some(reason) = &state.model_fault {
            return Some(format!("model fault: {reason}"));
        }
        if !session.has_model() {
            return Some("the installed model has no stored release to read its observation law from".into());
        }
        // A prior formed across a resumed stream's hole would be frozen by
        // the kernel at once: end the epoch before it forms.
        if state.retained_continuous.is_none()
            && state.model_unavailable.is_none()
            && state.public_sources.values().any(resumed_gap)
        {
            return Some("a public stream resumed after a gap before the prior formed".into());
        }
        match (&state.retained_continuous, &state.model_unavailable) {
            (Some(retained), _) if retained.observation_interrupted => Some(
                state
                    .model_unavailable
                    .clone()
                    .unwrap_or_else(|| "observation interrupted".into()),
            ),
            (None, Some(reason)) => Some(reason.clone()),
            _ => None,
        }
    }
    /// Poll the collector at the committed ingress cut, even while later frames queue.
    pub fn poll_workers(&mut self, engine: &mut Engine, now_ns: u64) -> Result<Vec<Note>> {
        let mut notes = Vec::new();
        while let Ok(report) = self.reports.try_recv() {
            match report {
                Report::LearnerUnavailable(reason) => self.status.refusal = Some(reason),
                Report::Progress(progress) => {
                    self.status.window_records = progress.records;
                    self.status.collected_records = progress.collected;
                    self.status.window_wire_bytes = progress.wire_bytes;
                    self.status.window_breaks = progress.breaks;
                    self.status.recovered_batches = progress.recovered;
                    self.status.window_aggressor_events = progress.aggressor_events;
                    self.status.online_statistics = progress.online;
                    self.status.online_statistics_failure = progress.online_failure;
                    // The collector's own refusal (it could not open a
                    // window). Its absence does not clear a fit's refusal.
                    if engine.state().continuous.is_none()
                        && let Some(refusal) = progress.refusal
                    {
                        self.status.refusal = Some(refusal);
                    }
                }
                Report::FitFailed(reason) => {
                    self.status.fit_running = false;
                    self.status.fits_failed += 1;
                    self.status.last_fit_failure = Some(reason.clone());
                    self.status.refusal = Some(format!("model build refused: {reason}"));
                    notes.push(Note {
                        phase: self.phase(engine.state()),
                        detail: format!("model build refused: {reason}"),
                        artifact_hash: None,
                    });
                }
                Report::Candidate { candidate, upgrade_epoch } => {
                    self.status.fit_running = false;
                    let state = engine.state();
                    if let Some(epoch) = upgrade_epoch {
                        match std::mem::replace(&mut self.upgrade, Upgrade::Idle) {
                            Upgrade::Fitting { seed_record, seed_batches }
                                if state.model_epoch == epoch
                                    && state.continuous_state.is_some()
                                    && state.model_fault.is_none()
                                    && state.model_unavailable.is_none() =>
                            {
                                self.upgrade = Upgrade::Waiting {
                                    candidate,
                                    seed_record,
                                    seed_batches,
                                };
                            }
                            _ => {
                                let reason = format!(
                                    "discarded upgrade candidate from inactive model epoch {epoch}"
                                );
                                self.status.upgrades_refused += 1;
                                self.status.last_upgrade = Some(reason.clone());
                                notes.push(Note {
                                    phase: self.phase(state),
                                    detail: reason,
                                    artifact_hash: Some(candidate.release.artifact_hash.clone()),
                                });
                            }
                        }
                    } else if state.continuous.is_none() {
                        self.candidate = Some(*candidate);
                        self.candidate_ready = Some(std::time::Instant::now());
                    }
                }
                Report::Scored(refilter) => {
                    self.status.fit_running = false;
                    if matches!(self.upgrade, Upgrade::Scoring { .. }) {
                        self.scored = Some(*refilter);
                    }
                }
                Report::ScoreFailed(reason) => {
                    self.status.fit_running = false;
                    if matches!(self.upgrade, Upgrade::Scoring { .. }) {
                        self.refuse_upgrade(engine, &mut notes, format!("candidate refilter refused: {reason}"));
                    }
                }
            }
        }
        if matches!(self.upgrade, Upgrade::Fitting { .. }) && !self.status.fit_running {
            // The fit failed (reported above): the installed model stays.
            self.upgrade = Upgrade::Idle;
        }
        let possible = self.fit_possible();
        if let Err(short) = &possible
            && engine.state().continuous.is_none()
            && self.candidate.is_none()
            && !self.status.fit_running
            && self.status.window_records >= self.policy.minimum_records
        {
            // Not a failed fit: none was started.
            self.status.refusal = Some(format!("no model build started: {short}"));
        }
        if possible.is_ok()
            && self
                .status
                .refusal
                .as_ref()
                .is_some_and(|reason| reason.starts_with("no model build started: "))
        {
            self.status.refusal = None;
        }
        if now_ns < self.policy.expires_ns()? && engine.state().continuous.is_none()
            && self.candidate.is_none() && !self.status.fit_running
                && possible.is_ok()
                && self.status.window_records >= self.policy.minimum_records
                && self.status.collected_records
                    >= self.fit_records.saturating_add(self.policy.minimum_records)
                && !engine
                    .state()
                    .public_sources
                    .values()
                    .any(|source| source.identified_gap())
                && let Ok(cut) = engine.journal_cut()
                && self
                    .items
                    .try_send(Item::Fit(Box::new(engine.state().clone()), cut, None))
                    .is_ok()
            {
                self.fit_records = self.status.collected_records;
                self.status.fit_running = true;
                self.status.fits_started += 1;
            }
        self.finish(engine.state(), &mut notes);
        Ok(notes)
    }
    /// One turn of the lifecycle on the single writer, at a quiet point of
    /// the loop. Every state change is a journaled Core event; a refused one
    /// leaves the kernel as it was and is reported.
    pub fn tick(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        active: &mut Option<ModelRelease>,
        now_ns: u64,
    ) -> Result<Vec<Note>> {
        let mut notes = Vec::new();
        let scored = self.scored.take();
        let expires_ns = self.policy.expires_ns()?;
        if now_ns >= expires_ns {
            self.candidate = None;
            self.status.refusal =
                Some("the mandate's absolute T has passed: no model epoch can start".into());
            self.finish(engine.state(), &mut notes);
            return Ok(notes);
        }
        // An epoch whose posterior cannot be reconstructed ends here; the
        // kernel refuses while an order or command of it is unresolved, and
        // the session's protective path keeps withdrawing them meanwhile.
        if let Some(reason) = Self::unrecoverable(engine.state(), session) {
            match engine.retire_continuous(&reason, now_ns.max(engine.state().clock_ns)) {
                Ok(_) => {
                    session.clear_model();
                    *active = None;
                    self.candidate = None;
                    self.fit_records = 0;
                    self.status.retired_epochs += 1;
                    self.status.artifact_hash = None;
                    self.status.calibration_version = None;
                    self.status.evidence_watermark = None;
                    // The window keeps its sequences: each already ended at
                    // the hole that ended this epoch, and the next epoch is
                    // fitted on evidence, not on the retired posterior.
                    notes.push(Note {
                        phase: Phase::Recovering,
                        detail: format!("model epoch retired: {reason}"),
                        artifact_hash: None,
                    });
                }
                Err(refused) => {
                    self.status.refusal =
                        Some(format!("{reason}; epoch retirement refused: {refused}"));
                }
            }
        }
        if engine.state().continuous.is_none() {
            // Without a model no posterior spans a resumed gap: give the
            // sources their new history origin so the next epoch can form.
            if engine.state().public_sources.values().any(resumed_gap) {
                engine.apply(Event::PublicHistoryOrigin {
                    now_ns: now_ns.max(engine.state().clock_ns),
                })?;
            }
            if let Some(candidate) = self.candidate.take() {
                match self.activate(engine, session, candidate) {
                    Ok(release) => {
                        let waited = self
                            .candidate_ready
                            .take()
                            .map(|ready| ready.elapsed().as_millis() as u64);
                        self.status.candidate_wait_ms = waited;
                        self.status.prior_wait_ms = None;
                        self.installed_at = Some(std::time::Instant::now());
                        notes.push(Note {
                            phase: Phase::ModelReady,
                            detail: format!(
                                "model epoch {} installed from evidence through Core sequence {} ({} ms after the candidate was ready){}",
                                engine.state().model_epoch,
                                self.status.evidence_watermark.unwrap_or(0),
                                waited.unwrap_or(0),
                                if self.status.diagnostic_only {
                                    "; diagnostic release, not production-admitted"
                                } else {
                                    ""
                                }
                            ),
                            artifact_hash: Some(release.artifact_hash.clone()),
                        });
                        *active = Some(release);
                    }
                    Err(reason) => {
                        self.status.fits_failed += 1;
                        self.status.refusal = Some(format!("model activation refused: {reason}"));
                        notes.push(Note {
                            phase: self.phase(engine.state()),
                            detail: format!("model activation refused: {reason}"),
                            artifact_hash: None,
                        });
                    }
                }
            }
        }
        self.supervise(engine, session, active, scored, now_ns, &mut notes)?;
        self.finish(engine.state(), &mut notes);
        Ok(notes)
    }
    fn refuse_upgrade(&mut self, engine: &mut Engine, notes: &mut Vec<Note>, reason: String) {
        engine.stop_history_tap();
        self.upgrade = Upgrade::Idle;
        self.status.upgrades_refused += 1;
        self.status.last_upgrade = Some(reason.clone());
        // The evidence that asked for a candidate has been answered: the
        // installed model stays and its shortfall accumulates anew.
        if let Some(monitor) = &mut self.monitor {
            monitor.cusum = 0.0;
        }
        notes.push(Note {
            phase: Phase::Active,
            detail: reason,
            artifact_hash: self.status.artifact_hash.clone(),
        });
    }
    /// The active model's misfit monitor and the replacement it may ask for.
    /// Nothing here reads a clock to decide: the model is rebuilt on
    /// accumulated predictive shortfall, and replaced only by a candidate
    /// that scored better on observations neither had seen.
    fn supervise(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        active: &mut Option<ModelRelease>,
        scored: Option<mm_core::engine::Refilter>,
        now_ns: u64,
        notes: &mut Vec<Note>,
    ) -> Result<()> {
        let Some(policy) = self.policy.upgrade.clone() else {
            return Ok(());
        };
        let state = engine.state();
        let live = state.continuous_state.is_some()
            && state.model_fault.is_none()
            && state.model_unavailable.is_none();
        let (Some(artifact), Some(record), true) =
            (&state.continuous, &state.continuous_likelihood, live)
        else {
            if !live && !matches!(self.upgrade, Upgrade::Idle) {
                // No candidate is refiltered onto a model that is not running.
                engine.stop_history_tap();
                self.upgrade = Upgrade::Idle;
            }
            if !live {
                self.monitor = None;
            }
            return Ok(());
        };
        let hash = artifact.identity()?.0;
        let reading = (record.batches, record.cumulative);
        let monitor = match &mut self.monitor {
            Some(monitor) if monitor.artifact_hash == hash && reading.0 >= monitor.last.0 => monitor,
            _ => self.monitor.insert(Monitor {
                artifact_hash: hash.clone(),
                origin: reading,
                last: reading,
                reference: None,
                cusum: 0.0,
            }),
        };
        let records = reading.0 - monitor.last.0;
        match monitor.reference {
            None if reading.0 - monitor.origin.0 >= policy.baseline_records => {
                monitor.reference =
                    Some((reading.1 - monitor.origin.1) / (reading.0 - monitor.origin.0) as f64);
            }
            Some(reference) if records > 0 => {
                // Sum over the new records of (reference − score − allowance).
                let shortfall =
                    records as f64 * (reference - policy.allowance) - (reading.1 - monitor.last.1);
                monitor.cusum = (monitor.cusum + shortfall).max(0.0);
            }
            _ => {}
        }
        monitor.last = reading;
        self.status.reference_log_score = monitor.reference;
        self.status.misfit_cusum = monitor.cusum;
        let cusum = monitor.cusum;
        if !cusum.is_finite() || cusum >= policy.stop_threshold {
            // The prediction has failed beyond the declared bound: the epoch
            // ends (the kernel abandons unsent quotes and halts new risk) and
            // the next one is built from evidence.
            engine.stop_history_tap();
            self.upgrade = Upgrade::Idle;
            self.monitor = None;
            engine.apply(Event::ModelFault {
                reason: format!(
                    "prediction misfit {cusum:.3} nats beyond the declared stop bound {}",
                    policy.stop_threshold
                ),
            })?;
            return Ok(());
        }
        match std::mem::replace(&mut self.upgrade, Upgrade::Idle) {
            Upgrade::Idle => {
                // A refused or failed candidate is not retried on the same
                // evidence: the window must have grown by the fit bound.
                if cusum >= policy.rebuild_threshold
                    && !self.status.fit_running
                    && self.fit_possible().is_ok()
                    && !state_has_gap(engine.state())
                    && self.status.window_records >= self.policy.minimum_records
                    && self.status.collected_records
                        >= self.fit_records.saturating_add(self.policy.minimum_records)
                {
                    let cut = engine.journal_cut()?;
                    let seed_record = cut.0;
                    if self
                        .items
                        .try_send(Item::Fit(Box::new(engine.state().clone()), cut, Some(self.rate_trial)))
                        .is_ok()
                    {
                        self.rate_trial = self.rate_trial.wrapping_add(1);
                        self.fit_records = self.status.collected_records;
                        self.status.fit_running = true;
                        self.status.fits_started += 1;
                        self.upgrade = Upgrade::Fitting {
                            seed_record,
                            seed_batches: reading.0,
                        };
                        notes.push(Note {
                            phase: Phase::Recalibrating,
                            detail: format!(
                                "prediction misfit {cusum:.3} nats reached the rebuild bound: building a candidate"
                            ),
                            artifact_hash: Some(hash),
                        });
                    }
                }
            }
            fitting @ Upgrade::Fitting { .. } => self.upgrade = fitting,
            Upgrade::Waiting {
                candidate,
                seed_record,
                seed_batches,
            } => {
                if reading.0 < seed_batches.saturating_add(policy.scoring_records) {
                    self.upgrade = Upgrade::Waiting {
                        candidate,
                        seed_record,
                        seed_batches,
                    };
                } else if let Err(reason) = session.check_replacement(engine, &candidate.release) {
                    self.refuse_upgrade(engine, notes, format!("candidate refused: {reason}"));
                } else {
                    let release = &candidate.release;
                    let refilter = mm_core::engine::Refilter::new(
                        release.artifact.clone(),
                        release.initial.clone(),
                        release.initial_flow.clone(),
                        release.support.clone(),
                        release.maximum_market_age_ns,
                        seed_record,
                    )?;
                    let capacity = if self.policy.learner_directory.is_some() {
                        policy.catch_up_records
                    } else {
                        policy.history_records
                    };
                    let cut = engine.start_history_tap(capacity)?;
                    let job = ScoreJob {
                        external_state: self.policy.learner_directory.as_ref().map(|_| Box::new(engine.state().clone())),
                        refilter,
                        cut: Some(cut),
                        records: Vec::new(),
                        core_wal: self.core_wal.clone(),
                        maximum_record_bytes: self.maximum_record_bytes,
                    };
                    if self.items.try_send(Item::Score(Box::new(job))).is_ok() {
                        self.status.fit_running = true;
                        self.upgrade = Upgrade::Scoring { candidate };
                    } else {
                        self.refuse_upgrade(engine, notes, "candidate refused: collector busy".into());
                    }
                }
            }
            Upgrade::Scoring { candidate } => {
                let Some(mut refilter) = scored else {
                    self.upgrade = Upgrade::Scoring { candidate };
                    return Ok(());
                };
                let (scored_records, incumbent, challenger) = refilter.scores();
                let gain = challenger - incumbent;
                let verdict = format!(
                    "candidate {} on {scored_records} unseen records: log score {challenger:.3} against the installed model's {incumbent:.3} (gain {gain:.3} nats, required {})",
                    candidate.release.artifact_hash, policy.minimum_log_score_gain
                );
                if scored_records < policy.scoring_records
                    || !gain.is_finite()
                    || gain < policy.minimum_log_score_gain
                {
                    self.refuse_upgrade(engine, notes, format!("kept the installed model; {verdict}"));
                    return Ok(());
                }
                let (records, overflowed) = engine.take_history_tap();
                let external = self.policy.learner_directory.is_some();
                if overflowed && !external {
                    self.refuse_upgrade(
                        engine,
                        notes,
                        format!("kept the installed model: scoring outlasted the retained history; {verdict}"),
                    );
                    return Ok(());
                }
                if overflowed || records.len() > policy.catch_up_records {
                    let external_state = self.policy.learner_directory.as_ref().map(|_| Box::new(engine.state().clone()));
                    let cut = if external {
                        // The learner reads the entire missed suffix from WAL. Start a
                        // fresh bounded tail for the writer at that same durable cut.
                        Some(engine.start_history_tap(policy.catch_up_records)?)
                    } else { None };
                    let job = ScoreJob {
                        external_state,
                        refilter,
                        cut,
                        records: if cut.is_some() { Vec::new() } else { records },
                        core_wal: self.core_wal.clone(),
                        maximum_record_bytes: self.maximum_record_bytes,
                    };
                    if self.items.try_send(Item::Score(Box::new(job))).is_ok() {
                        self.status.fit_running = true;
                        self.upgrade = Upgrade::Scoring { candidate };
                    } else {
                        self.refuse_upgrade(engine, notes, "candidate refused: collector busy".into());
                    }
                    return Ok(());
                }
                // The writer finishes the refilter over the few records
                // committed since, then installs model and posterior in one
                // journaled event. The release is durable on disk first.
                let installed = (|| -> Result<()> {
                    for (sequence, before, event, after) in &records {
                        refilter.visit(*sequence, before, event, after)?;
                    }
                    let release = &candidate.release;
                    promote_release(
                        &candidate.staged,
                        &release_path(&self.directory, engine.state().model_epoch, &release.artifact_hash),
                    )?;
                    session.replace_model_prepared(engine, release, refilter, now_ns.max(engine.state().clock_ns))?;
                    Ok(())
                })();
                engine.stop_history_tap();
                match installed {
                    Ok(()) => {
                        self.status.upgrades += 1;
                        self.status.last_upgrade = Some(format!("installed; {verdict}"));
                        self.status.artifact_hash = Some(candidate.release.artifact_hash.clone());
                        self.status.calibration_version = Some(candidate.calibration_version.clone());
                        self.status.evidence_watermark = Some(candidate.watermark);
                        self.status.diagnostic_only = candidate.diagnostic_only;
                        self.monitor = None;
                        notes.push(Note {
                            phase: Phase::Active,
                            detail: format!("model replaced by refiltered candidate; {verdict}"),
                            artifact_hash: Some(candidate.release.artifact_hash.clone()),
                        });
                        *active = Some(candidate.release.into_release());
                    }
                    Err(reason) => self.refuse_upgrade(
                        engine,
                        notes,
                        format!("kept the installed model: replacement refused ({reason}); {verdict}"),
                    ),
                }
            }
        }
        Ok(())
    }
    fn finish(&mut self, state: &State, notes: &mut Vec<Note>) {
        let phase = self.phase(state);
        if phase != self.status.phase {
            notes.push(Note {
                phase,
                detail: format!("{:?} -> {:?}", self.status.phase, phase),
                artifact_hash: self.status.artifact_hash.clone(),
            });
            self.status.phase = phase;
        }
        self.status.epoch = state.model_epoch;
        if state.continuous.is_none() {
            self.installed_at = None;
        } else if state.continuous_state.is_some()
            && let Some(installed) = self.installed_at.take()
        {
            self.status.prior_wait_ms = Some(installed.elapsed().as_millis() as u64);
        }
        if matches!(phase, Phase::Active | Phase::Recalibrating) {
            self.status.refusal = None;
        }
    }
    /// Installs a candidate: the release is durable on disk before the
    /// kernel journals its installation, and the kernel journals it before
    /// any decision can read it. The seed must still describe the account.
    /// The fit thread already wrote the file and encoded the artifact for the
    /// journal; here the file is renamed and the encoding copied.
    fn activate(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        candidate: Candidate,
    ) -> Result<ModelRelease> {
        if candidate.account != account_fingerprint(engine.state())? {
            return Err(
                "ledger, orders or commands changed since the seed state: the candidate is stale"
                    .into(),
            );
        }
        if engine
            .state()
            .public_sources
            .values()
            .any(|source| source.identified_gap())
        {
            return Err("a public source has an identified gap: no prior can form across it".into());
        }
        let epoch = engine
            .state()
            .model_epoch
            .checked_add(1)
            .ok_or("model epoch overflow")?;
        promote_release(
            &candidate.staged,
            &release_path(&self.directory, epoch, &candidate.release.artifact_hash),
        )?;
        session.configure_model(engine, &candidate.release)?;
        self.status.artifact_hash = Some(candidate.release.artifact_hash.clone());
        self.status.calibration_version = Some(candidate.calibration_version);
        self.status.evidence_watermark = Some(candidate.watermark);
        self.status.diagnostic_only = candidate.diagnostic_only;
        self.status.refusal = None;
        Ok(candidate.release.into_release())
    }
    /// `model_lifecycle.json` next to `status.json`, rewritten on change.
    /// Diagnostic only: a failure changes nothing in the service.
    pub fn publish_status(&mut self) {
        self.writer.publish(&self.status);
    }
    pub fn shadow(&self) -> bool {
        self.shadow
    }
}
