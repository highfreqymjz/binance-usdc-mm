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
use crate::{
    Result,
    execution::Binding,
    release_builder::{Generator, SeedRequest},
    release_calibration::Plan,
    session::{Session, TappedBatch},
    training_export::{Assembler, Dataset},
};
use mm_core::{
    contracts::ModelRelease,
    engine::{Engine, Event, State},
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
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
    /// Where built releases are kept (`release-<epoch>-<artifact hash>.json`).
    /// Default: `model/` next to the core WAL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<PathBuf>,
}
impl Policy {
    pub fn validate(&self) -> Result<()> {
        if !self.mandate.is_object()
            || !(self.execution_latency_seconds.is_finite()
                && self.execution_latency_seconds > 0.0)
            || self.minimum_records == 0
            || self.window_wire_bytes == 0
            || self.window_wire_bytes > crate::training_export::MAXIMUM_DATASET_WIRE_BYTES / 2
        {
            return Err(
                "invalid model lifecycle policy: mandate object, positive latency and record \
                 bound, and a window generation of at most half the dataset wire bound"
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
    /// Model epochs installed on this journal (Core `model_epoch`).
    pub epoch: u64,
    pub artifact_hash: Option<String>,
    pub calibration_version: Option<String>,
    /// Core sequence of the state the installed model was seeded from.
    pub evidence_watermark: Option<u64>,
    pub window_records: u64,
    pub window_wire_bytes: u64,
    /// Batches the collector could not take (its queue was full).
    pub dropped_batches: u64,
    pub fits_started: u64,
    pub fits_failed: u64,
    pub fit_running: bool,
    /// Why there is no usable model now, in the builder's or kernel's words.
    pub refusal: Option<String>,
    /// The built release passed `build_diagnostic` only (Shadow): it is not
    /// production-admitted and can never authorize a send.
    pub diagnostic_only: bool,
    pub retired_epochs: u64,
    pub send_authorized: bool,
}

/// A built release with the evidence identity it was built from.
pub struct Candidate {
    pub release: ModelRelease,
    pub calibration_version: String,
    pub dataset_sha256: String,
    /// Core sequence of the seed state.
    pub watermark: u64,
    /// Fingerprint of ledger, orders and commands at the seed state.
    pub account: String,
    pub diagnostic_only: bool,
}

enum Item {
    Batch {
        batch: Box<TappedBatch>,
        raw: Option<Vec<u8>>,
        state: Box<State>,
        now_ns: u64,
    },
    /// The service could not hand over one or more batches.
    Break(&'static str),
    /// Build a candidate at this state from the window.
    Fit(Box<State>),
}

struct Progress {
    records: u64,
    wire_bytes: u64,
    refusal: Option<String>,
}

enum Report {
    Progress(Progress),
    Candidate(Box<Candidate>),
    FitFailed(String),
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
    // The venue's own next funding settlement, when the mandate leaves it to
    // the observed forecast. The generator refuses a T at or after it.
    if object.get("next_funding_ns").is_none_or(serde_json::Value::is_null) {
        let forecast = state
            .funding_forecast
            .as_ref()
            .ok_or("no funding forecast observed: next funding settlement unknown")?;
        object.insert(
            "next_funding_ns".into(),
            forecast
                .next_funding_ms
                .checked_mul(1_000_000)
                .ok_or("funding time overflow")?
                .into(),
        );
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
    if generator.sizing.is_some() {
        let mark = state
            .official_mark
            .as_ref()
            .ok_or("a capital-sized mandate needs the official mark")?
            .price_atoms;
        crate::release_builder::resolve_sizing(&mut generator, mark)?;
    }
    Ok(generator)
}

/// Calibrates and builds a release for the seed at `state` from `dataset`.
/// The same calls, in the same order, as `release-plan`, `calibrate-release`
/// and `build-release`; nothing here is a shortened model.
fn build(
    policy: &Policy,
    generator: Generator,
    state: &State,
    dataset: &Dataset,
    shadow: bool,
) -> Result<Candidate> {
    let plan = Plan {
        qualification: None,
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
    let bytes = serde_json::to_vec(dataset).map_err(|e| e.to_string())?;
    let (request, report) = crate::release_calibration::calibrate(&plan, &bytes, None)?;
    // Real requires production admission. Shadow may inspect a structurally
    // valid release whose error terms are explicitly Unknown; it says so.
    let (release, diagnostic_only) = if shadow {
        match request.clone().build() {
            Ok(release) => (release, false),
            Err(_) => (request.build_diagnostic()?, true),
        }
    } else {
        (request.build()?, false)
    };
    if shadow {
        release.validate()?;
    } else {
        release.admit()?;
    }
    Ok(Candidate {
        release,
        calibration_version: report.calibration_version.clone(),
        dataset_sha256: report.dataset_sha256.clone(),
        watermark: state.sequence,
        account: account_fingerprint(state)?,
        diagnostic_only,
    })
}

/// The evidence window: the generation being filled and the full one before
/// it. A full generation is closed (its open sequence ends there) and the
/// oldest is dropped, so memory is bounded by two generations and the only
/// artificial sequence boundary is one per generation.
struct Window {
    previous: Option<Assembler>,
    current: Option<Assembler>,
}
impl Window {
    fn records(&self) -> u64 {
        self.previous.as_ref().map_or(0, Assembler::records)
            + self.current.as_ref().map_or(0, Assembler::records)
    }
    fn wire_bytes(&self) -> u64 {
        (self.previous.as_ref().map_or(0, Assembler::wire_bytes)
            + self.current.as_ref().map_or(0, Assembler::wire_bytes)) as u64
    }
    fn dataset(
        &self,
        symbol: &str,
        prior: (f64, mm_core::joint::qvi::State),
    ) -> Result<Dataset> {
        let caveats = || {
            vec![
                "live public window of this service's own committed batches; not verified against a live venue as an order outcome".into(),
                "model clock is exact integer apply time minus the fixed spec.time_origin_ns, converted to relative seconds".into(),
                "every record is conditioned on the release's initial flow; own-order flows need the Core WAL's decisions".into(),
            ]
        };
        let current = self
            .current
            .as_ref()
            .ok_or("evidence window is empty")?
            .snapshot("live_window", symbol, vec![], Some(prior.clone()), caveats())?;
        let Some(previous) = &self.previous else {
            return Ok(current);
        };
        let mut merged = previous.snapshot("live_window", symbol, vec![], Some(prior), caveats())?;
        merged.receipt_audit.extend(current.receipt_audit);
        merged.wire_payloads.extend(current.wire_payloads);
        merged.sequences.extend(current.sequences);
        merged.annotations.extend(current.annotations);
        for (key, n) in current.signatures {
            *merged.signatures.entry(key).or_default() += n;
        }
        for (key, n) in current.breaks {
            *merged.breaks.entry(key).or_default() += n;
        }
        merged.replayed += current.replayed;
        merged.validate()?;
        Ok(merged)
    }
}

/// A gap `PublicCursor::rebase_origin` gives a new history origin: the
/// stream is live again at a known position.
fn resumed_gap(source: &mm_core::input::PublicCursor) -> bool {
    matches!(
        source.gap,
        Some(
            mm_core::input::PublicGap::ConnectionChanged
                | mm_core::input::PublicGap::AggregateTradeGap
                | mm_core::input::PublicGap::LateHistorical
        )
    )
}

fn lower_priority() {
    // Fitting and assembly never compete with the single writer for a core
    // at equal priority. Linux applies the nice value to the calling thread.
    #[cfg(target_os = "linux")]
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, 19);
    }
}

fn collect(
    policy: Policy,
    binding: Binding,
    shadow: bool,
    items: Receiver<Item>,
    reports: std::sync::mpsc::Sender<Report>,
) {
    lower_priority();
    let symbol = binding.contract.identity.instrument.clone();
    let mut window = Window {
        previous: None,
        current: None,
    };
    let mut refusal: Option<String> = None;
    let mut fit: Option<std::thread::JoinHandle<()>> = None;
    let mut since_report = 0u64;
    let mut reported: Option<String> = None;
    let mut last_receive_ns = 0u64;
    for item in items {
        match item {
            Item::Break(reason) => {
                if let Some(current) = &mut window.current {
                    current.end(reason);
                }
            }
            Item::Batch {
                batch,
                raw,
                state,
                now_ns,
            } => {
                if window.current.is_none() {
                    // The window's observation contract is the mandate's;
                    // its prior is provisional until a fit names the seed.
                    match generator(&policy, &binding, &state).and_then(|g| g.spec()) {
                        Ok(spec) => match Assembler::with_capacity(spec, policy.window_wire_bytes) {
                            Ok(assembler) => {
                                window.current = Some(assembler);
                                refusal = None;
                            }
                            Err(reason) => refusal = Some(reason),
                        },
                        Err(reason) => refusal = Some(reason),
                    }
                }
                // The dataset's clock is the receive time, as in the replayed
                // export (`training_export`): a record's model time is its
                // own receipt, not the later instant the kernel applied it.
                let mut batch = *batch;
                let _ = now_ns;
                let receive_ns = batch.frame.receive_ns;
                batch.apply_ns = receive_ns;
                if let Some(current) = &mut window.current {
                    if receive_ns < last_receive_ns {
                        current.end("receive_clock_regressed");
                    }
                    match current.push(&state, &batch, receive_ns, raw.as_deref()) {
                        Ok(()) => {}
                        Err(reason) if reason == crate::training_export::WIRE_CAPACITY_EXCEEDED => {
                            // The generation is full: close it and start the
                            // next under the same observation contract.
                            let spec = current.spec().clone();
                            current.end("window_generation_full");
                            match Assembler::with_capacity(spec, policy.window_wire_bytes) {
                                Ok(next) => window.previous = window.current.replace(next),
                                Err(reason) => refusal = Some(reason),
                            }
                        }
                        // The batch's own evidence identity is bad: it ends
                        // the sequence and is not a record.
                        Err(reason) => current.end(&format!("rejected batch: {reason}")),
                    }
                }
                last_receive_ns = receive_ns;
                since_report += 1;
            }
            Item::Fit(state) => {
                if fit.as_ref().is_some_and(|handle| !handle.is_finished()) {
                    let _ = reports.send(Report::FitFailed("a fit is already running".into()));
                    continue;
                }
                let prepared = generator(&policy, &binding, &state).and_then(|g| {
                    let spec = g.spec()?;
                    let dataset = window.dataset(&symbol, (spec.prior_time, spec.initial))?;
                    if mm_core::joint::controller::fingerprint(&dataset.spec.features)?
                        != mm_core::joint::controller::fingerprint(&g.features())?
                    {
                        return Err("evidence window was collected under other features".into());
                    }
                    Ok((g, dataset))
                });
                match prepared {
                    Err(reason) => {
                        let _ = reports.send(Report::FitFailed(reason));
                    }
                    Ok((g, dataset)) => {
                        let (policy, sender) = (policy.clone(), reports.clone());
                        let spawned = std::thread::Builder::new()
                            .name("model-fit".into())
                            .spawn(move || {
                                lower_priority();
                                let result = std::panic::catch_unwind(
                                    std::panic::AssertUnwindSafe(|| {
                                        build(&policy, g, &state, &dataset, shadow)
                                    }),
                                )
                                .unwrap_or_else(|_| Err("model fit panicked".into()));
                                let _ = sender.send(match result {
                                    Ok(candidate) => Report::Candidate(Box::new(candidate)),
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
        if since_report >= 256 || refusal != reported {
            since_report = 0;
            reported = refusal.clone();
            if reports
                .send(Report::Progress(Progress {
                    records: window.records(),
                    wire_bytes: window.wire_bytes(),
                    refusal: refusal.clone(),
                }))
                .is_err()
            {
                return;
            }
        }
    }
}

pub struct Lifecycle {
    policy: Policy,
    directory: PathBuf,
    shadow: bool,
    items: SyncSender<Item>,
    reports: Receiver<Report>,
    status: Status,
    written: Option<Status>,
    candidate: Option<Candidate>,
    /// Window records at the last fit request.
    fit_records: u64,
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

fn write_durable(path: &Path, body: &[u8]) -> Result<()> {
    use std::io::Write;
    let directory = path.parent().ok_or("release path has no directory")?;
    let temporary = path.with_extension("json.new");
    let mut file = std::fs::File::create(&temporary).map_err(|e| e.to_string())?;
    file.write_all(body).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    std::fs::rename(&temporary, path).map_err(|e| e.to_string())?;
    std::fs::File::open(directory)
        .and_then(|d| d.sync_all())
        .map_err(|e| e.to_string())
}

impl Lifecycle {
    pub fn start(policy: Policy, binding: &Binding, state_dir: &Path, shadow: bool) -> Result<Self> {
        policy.validate()?;
        let directory = policy
            .directory
            .clone()
            .unwrap_or_else(|| state_dir.join("model"));
        std::fs::create_dir_all(&directory).map_err(|e| format!("{}: {e}", directory.display()))?;
        let (items, queue) = sync_channel(COLLECTOR_QUEUE);
        let (sender, reports) = std::sync::mpsc::channel();
        {
            let (policy, binding) = (policy.clone(), binding.clone());
            std::thread::Builder::new()
                .name("model-collector".into())
                .spawn(move || collect(policy, binding, shadow, queue, sender))
                .map_err(|e| e.to_string())?;
        }
        Ok(Self {
            policy,
            directory,
            shadow,
            items,
            reports,
            status: Status {
                phase: Phase::Bootstrapping,
                epoch: 0,
                artifact_hash: None,
                calibration_version: None,
                evidence_watermark: None,
                window_records: 0,
                window_wire_bytes: 0,
                dropped_batches: 0,
                fits_started: 0,
                fits_failed: 0,
                fit_running: false,
                refusal: None,
                diagnostic_only: false,
                retired_epochs: 0,
                send_authorized: false,
            },
            written: None,
            candidate: None,
            fit_records: 0,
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
        session.configure_model(engine, release.clone())?;
        self.status.artifact_hash = Some(hash);
        Ok(Some(release))
    }
    /// Hands the batches the session committed for `raw` to the collector,
    /// with the Core state they left. Never blocks the single writer: a full
    /// queue drops the batch and the window records a break.
    pub fn observe(&mut self, engine: &Engine, session: &mut Session, raw: Option<&[u8]>, now_ns: u64) {
        // Records received while an own order is live, and private records,
        // are conditioned on flows only the Core WAL's decisions name: they
        // are not part of the public window (as in the offline export).
        let own_flow = engine.state().orders.values().any(|o| !o.order.terminal);
        for batch in session.take_tapped() {
            if own_flow || batch.frame.source.starts_with("private/") {
                if self.items.try_send(Item::Break("own_order_flow")).is_err() {
                    self.broken = true;
                }
                continue;
            }
            if self.broken {
                match self.items.try_send(Item::Break("collector_queue_full")) {
                    Ok(()) => self.broken = false,
                    Err(_) => {
                        self.status.dropped_batches += 1;
                        continue;
                    }
                }
            }
            let item = Item::Batch {
                batch: Box::new(batch),
                raw: raw.map(<[u8]>::to_vec),
                state: Box::new(engine.state().clone()),
                now_ns,
            };
            if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) =
                self.items.try_send(item)
            {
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
            return if self.status.fit_running || self.candidate.is_some() {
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
        while let Ok(report) = self.reports.try_recv() {
            match report {
                Report::Progress(progress) => {
                    self.status.window_records = progress.records;
                    self.status.window_wire_bytes = progress.wire_bytes;
                    if engine.state().continuous.is_none() {
                        self.status.refusal = progress.refusal;
                    }
                }
                Report::FitFailed(reason) => {
                    self.status.fit_running = false;
                    self.status.fits_failed += 1;
                    self.status.refusal = Some(format!("model build refused: {reason}"));
                    notes.push(Note {
                        phase: self.phase(engine.state()),
                        detail: format!("model build refused: {reason}"),
                        artifact_hash: None,
                    });
                }
                Report::Candidate(candidate) => {
                    self.status.fit_running = false;
                    self.candidate = Some(*candidate);
                }
            }
        }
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
                        notes.push(Note {
                            phase: Phase::ModelReady,
                            detail: format!(
                                "model epoch {} installed from evidence through Core sequence {}{}",
                                engine.state().model_epoch,
                                self.status.evidence_watermark.unwrap_or(0),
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
            } else if !self.status.fit_running
                && self.status.window_records
                    >= self.fit_records.saturating_add(self.policy.minimum_records)
                && !engine
                    .state()
                    .public_sources
                    .values()
                    .any(|source| source.identified_gap())
                && self
                    .items
                    .try_send(Item::Fit(Box::new(engine.state().clone())))
                    .is_ok()
            {
                self.fit_records = self.status.window_records;
                self.status.fit_running = true;
                self.status.fits_started += 1;
            }
        }
        self.finish(engine.state(), &mut notes);
        Ok(notes)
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
        if matches!(phase, Phase::Active | Phase::Recalibrating) {
            self.status.refusal = None;
        }
    }
    /// Installs a candidate: the release is durable on disk before the
    /// kernel journals its installation, and the kernel journals it before
    /// any decision can read it. The seed must still describe the account.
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
        let path = release_path(&self.directory, epoch, &candidate.release.artifact_hash);
        write_durable(
            &path,
            &serde_json::to_vec(&candidate.release).map_err(|e| e.to_string())?,
        )?;
        session.configure_model(engine, candidate.release.clone())?;
        self.status.artifact_hash = Some(candidate.release.artifact_hash.clone());
        self.status.calibration_version = Some(candidate.calibration_version);
        self.status.evidence_watermark = Some(candidate.watermark);
        self.status.diagnostic_only = candidate.diagnostic_only;
        self.status.refusal = None;
        Ok(candidate.release)
    }
    /// `model_lifecycle.json` next to `status.json`, rewritten on change.
    /// Diagnostic only: a failure changes nothing in the service.
    pub fn write_status(&mut self, state_dir: &Path) {
        if self.written.as_ref() == Some(&self.status) {
            return;
        }
        let path = state_dir.join("model_lifecycle.json");
        let temporary = state_dir.join("model_lifecycle.json.new");
        if let Ok(bytes) = serde_json::to_vec_pretty(&self.status)
            && std::fs::write(&temporary, bytes).is_ok()
            && std::fs::rename(&temporary, &path).is_ok()
        {
            self.written = Some(self.status.clone());
        }
    }
    pub fn shadow(&self) -> bool {
        self.shadow
    }
}
