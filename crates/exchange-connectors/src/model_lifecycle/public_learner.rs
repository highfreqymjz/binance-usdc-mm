//! Public market learning: the Learning Core on public evidence alone.
//!
//! It follows the Trader's committed Core WAL (read-only, by sequence, chain
//! hash and physical read position), passes each batch through the session's
//! ingestion gates, keeps a bounded rolling window of what the fit reads of
//! each accepted record (the journal remains the audit), fits the physical-time Hawkes law of the aggressor stream with
//! the same plan a generated release uses, and keeps a market model
//! candidate that later real events score prospectively. A new fit becomes
//! a challenger and replaces the candidate only if it predicts the events
//! that arrive after it better than the candidate does.
//!
//! It needs no capital, inventory, horizon, exit law or own-order evidence,
//! and produces none of what those would qualify: a `MarketCandidate` is
//! market dynamics with their evidence, not a `ModelRelease`, and no fill,
//! exit, markout or profit is implied by it. The economic gates of the full
//! lifecycle are untouched; this entry does not pass through them because
//! it claims nothing they guard.
use super::*;
use crate::{
    daemon::ConfigFile,
    learning_store::{CoreWatermark, PendingIndex},
    training_export::{PublicEvent, PublicRun},
};
use mm_core::joint::{hawkes::Parameters, online::OnlineFilter};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    time::{Duration, Instant},
};

const SNAPSHOT: &str = "public-state-v3.json.gz";
const WINDOW_FORMAT: &str = "public-runs-v1";
const STATUS: &str = "public-learner.json";
const STATUS_INTERVAL: Duration = Duration::from_secs(5);
const CANDIDATE_VERSION: u32 = 2;

/// What public market learning observes and how much of it it keeps. Every
/// value is the operator's declaration of an observation contract or a
/// resource bound; none is an economic scope.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicLearning {
    /// The learner's own absolute state directory.
    pub directory: PathBuf,
    /// Fixed origin of the model clock (ns).
    pub time_origin_ns: u64,
    pub schema: mm_core::observation::Schema,
    /// Book levels per side of the depth imbalance covariate.
    pub imbalance_levels: usize,
    /// Market support of an accepted record (spread, mark and reference
    /// ranges); its order and inventory bounds are not read here.
    pub support: mm_core::contracts::SupportDomain,
    pub maximum_market_age_ns: u64,
    /// Accepted records the rolling window holds; the oldest leave as new
    /// ones arrive. A resource bound, not a claim that so many are needed.
    pub window_receipts: usize,
    /// Accepted records before the first fit and between fits. A bound on
    /// how often a fit runs, not a claim that so many suffice.
    pub minimum_records: u64,
    /// Accepted records a challenger and the candidate are both scored on
    /// before one of them is kept.
    pub scoring_records: u64,
    /// Declared deployment latency of the Hawkes plan (s).
    pub execution_latency_seconds: f64,
    pub holdout_fraction: f64,
}
impl PublicLearning {
    pub fn validate(&self) -> Result<()> {
        if !self.directory.is_absolute()
            || self.imbalance_levels == 0
            || self.window_receipts == 0
            || self.minimum_records == 0
            || self.scoring_records == 0
            || self.maximum_market_age_ns == 0
            || !(self.execution_latency_seconds.is_finite() && self.execution_latency_seconds > 0.0)
            || !(self.holdout_fraction > 0.0 && self.holdout_fraction < 1.0)
        {
            return Err(
                "invalid public learning policy: an absolute directory, positive levels, window, \
                 record and age bounds, a positive latency and a holdout fraction in (0, 1)"
                    .into(),
            );
        }
        self.spec().map(|_| ())
    }
    fn spec(&self) -> Result<crate::training_export::Spec> {
        crate::release_builder::public_market_spec(
            self.time_origin_ns,
            &self.schema,
            self.imbalance_levels,
            &self.support,
            self.maximum_market_age_ns,
        )
    }
}

/// Identity of a learner's contract with its Trader: its checkpoints and its
/// WAL retention acknowledgement belong to exactly this policy and binding.
pub(crate) fn identity(policy: &PublicLearning, binding: &Binding) -> Result<String> {
    mm_core::joint::controller::fingerprint(&("public-market-learner-v1", policy, binding))
}

fn checkpoint_identity(policy: &PublicLearning, binding: &Binding) -> Result<String> {
    mm_core::joint::controller::fingerprint(&(
        "public-market-checkpoint-v2",
        binding,
        policy.time_origin_ns,
        &policy.schema,
        policy.imbalance_levels,
        &policy.support,
        policy.maximum_market_age_ns,
        policy.window_receipts,
        policy.scoring_records,
        policy.execution_latency_seconds,
        policy.holdout_fraction,
    ))
}

/// A fitted law of the public aggressor stream with the evidence it came
/// from. Market dynamics only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketCandidate {
    pub version: u32,
    pub instrument: String,
    pub learner_contract: String,
    pub time_origin_ns: u64,
    pub parameters: Parameters,
    pub parameters_sha256: String,
    /// The window the law was fitted on (`public-runs-v1`: the model clock
    /// origin and its runs of public events), its accepted records and the
    /// Core WAL cut it ends at.
    pub window_sha256: String,
    pub window_records: u64,
    pub trained_through: CoreWatermark,
    pub plan_sha256: String,
    pub split_time: f64,
    pub time_resolution: f64,
    pub train_events: usize,
    pub holdout_events: usize,
    /// Held-out log-likelihood of the law and of a Poisson baseline on the
    /// same events of the fitted window (after `split_time`).
    pub holdout_log_likelihood: f64,
    pub holdout_poisson_log_likelihood: f64,
    pub note: String,
    pub caveats: Vec<String>,
}

/// A candidate and its prospective score: the online likelihood of every
/// record accepted since it was fitted.
#[derive(Serialize, Deserialize)]
struct Scored {
    candidate: MarketCandidate,
    filter: OnlineFilter,
    ordinal: Option<u64>,
    failure: Option<String>,
}
impl Scored {
    fn new(candidate: MarketCandidate) -> Result<Self> {
        Ok(Self {
            filter: OnlineFilter::new(&candidate.parameters, ONLINE_CLOCK)?,
            candidate,
            ordinal: None,
            failure: None,
        })
    }
    fn observe(&mut self, record: crate::training_export::AcceptedRecord, watermark: u64) {
        if self.failure.is_some() {
            return;
        }
        if self.ordinal != Some(record.ordinal) {
            self.filter.interrupt();
            self.ordinal = Some(record.ordinal);
        }
        let Some(time) = record.exchange_time else {
            self.filter.interrupt();
            return;
        };
        let law = &self.candidate.parameters;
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
        if let Err(reason) = self.filter.observe(
            law,
            time,
            &events,
            covariates.as_ref().map(|values| values.as_slice()),
            watermark,
        ) {
            self.failure = Some(reason);
        }
    }
    fn log_likelihood(&self) -> f64 {
        self.filter.stats.log_likelihood()
    }
}

/// A fit waiting for the events that decide between it and the candidate.
#[derive(Serialize, Deserialize)]
struct Challenge {
    scored: Scored,
    /// The candidate's prospective log-likelihood and the accepted-record
    /// count when the challenge began: both are scored on what follows.
    incumbent_reference: Scored,
    collected_start: u64,
}

/// One uninterrupted observed sequence in the window. `serial` names it
/// to the scores: a record of another run is not a continuation.
#[derive(Serialize, Deserialize)]
struct Run {
    serial: u64,
    start: f64,
    events: std::collections::VecDeque<PublicEvent>,
}

#[derive(Default, Serialize, Deserialize)]
struct PublicState {
    position: Option<(u64, [u8; 32], Arc<State>)>,
    /// The request budget's readiness of the state at `position`. A state
    /// does not read it back from its own encoding (as a Core checkpoint
    /// carries it in its header), and a replay continued from a state
    /// without it refuses the next exclusive-window record.
    #[serde(default)]
    requests_ready: Option<[bool; 2]>,
    #[serde(default)]
    wal_position: Option<mm_core::journal::ReadPosition>,
    /// The session's ingestion gates. It holds no records: each accepted
    /// one is taken out as a `PublicEvent` at once.
    gate: Option<Assembler>,
    /// The rolling window, oldest first: at most `window_receipts` accepted
    /// records, the oldest leaving as new ones arrive.
    runs: std::collections::VecDeque<Run>,
    run_serial: u64,
    #[serde(skip)]
    held: usize,
    #[serde(skip)]
    aggressors: [u64; 2],
    collected: u64,
    last_receive_ns: u64,
    /// `collected` when the last fit was started.
    fitted_at: u64,
    incumbent: Option<Scored>,
    challenger: Option<Challenge>,
    fits_started: u64,
    fits_refused: u64,
    promotions: u64,
    rejections: u64,
    last_refusal: Option<String>,
    last_decision: Option<String>,
}

/// What the operator reads (`public-learner.json`).
#[derive(Serialize)]
struct Recovery {
    checkpoint_loaded: bool,
    wal_sequence: Option<u64>,
    window_records: usize,
    incumbent_parameters_sha256: Option<String>,
    challenger_parameters_sha256: Option<String>,
}

#[derive(Serialize)]
struct Status<'a> {
    recovery: &'a Recovery,
    contract: &'a str,
    wal_sequence: Option<u64>,
    wal_chain_sha256: Option<String>,
    collected_records: u64,
    window_records: u64,
    window_runs: u64,
    window_breaks: std::collections::BTreeMap<String, u64>,
    window_aggressor_events: [u64; 2],
    fit_running: bool,
    fits_started: u64,
    fits_refused: u64,
    promotions: u64,
    rejections: u64,
    last_refusal: &'a Option<String>,
    last_decision: &'a Option<String>,
    candidate: Option<&'a MarketCandidate>,
    candidate_online: Option<&'a mm_core::joint::online::OnlineStats>,
    candidate_online_failure: Option<&'a String>,
    challenger: Option<&'a MarketCandidate>,
    challenger_online: Option<&'a mm_core::joint::online::OnlineStats>,
    /// None of this is an order outcome or an economic qualification.
    economic_qualification: &'static str,
}

fn publish_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let directory = path
        .parent()
        .ok_or("public learner path has no directory")?;
    let tmp = path.with_extension("partial");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    serde_json::to_writer(&mut file, value).map_err(|e| e.to_string())?;
    file.flush()
        .and_then(|_| file.sync_all())
        .map_err(|e| e.to_string())?;
    drop(file);
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    sync_directory(directory)
}

impl PublicState {
    /// Takes one committed public batch through the gates, and what they
    /// accept into the window and the scores.
    fn consume(
        &mut self,
        policy: &PublicLearning,
        spec: &crate::training_export::Spec,
        imbalance_axis: usize,
        batch: &TappedBatch,
    ) -> Result<()> {
        let state = &batch.applied_state;
        if state.orders.values().any(|o| !o.order.terminal)
            || batch.frame.source.starts_with("private/")
        {
            if let Some(gate) = &mut self.gate {
                gate.end("own_order_flow");
            }
            return Ok(());
        }
        if self.gate.is_none() {
            self.gate = Some(Assembler::with_capacity(
                spec.clone(),
                crate::training_export::MAXIMUM_DATASET_WIRE_BYTES / 3,
            )?);
        }
        let gate = self.gate.as_mut().ok_or("public gate was not opened")?;
        let receive_ns = batch.frame.receive_ns;
        if receive_ns < self.last_receive_ns {
            gate.end("receive_clock_regressed");
        }
        // The Core journal holds no original wire bytes: canonical identity.
        if let Err(reason) = gate.push(state, batch, batch.apply_ns, None) {
            gate.end(&format!("rejected batch: {reason}"));
        }
        for piece in gate.take_public(imbalance_axis) {
            if !(piece.continues && !self.runs.is_empty()) {
                // A run that never held a record leaves nothing behind.
                if self.runs.back().is_some_and(|run| run.events.is_empty()) {
                    self.runs.pop_back();
                }
                self.run_serial += 1;
                self.runs.push_back(Run {
                    serial: self.run_serial,
                    start: piece.start,
                    events: Default::default(),
                });
            }
            let run = self
                .runs
                .back_mut()
                .ok_or("public window has no open run")?;
            for event in piece.events {
                run.events.push_back(event);
                self.held += 1;
                for (count, seen) in self.aggressors.iter_mut().zip(event.aggressors()) {
                    *count += u64::from(seen);
                }
                self.collected = self.collected.saturating_add(1);
                let record = crate::training_export::AcceptedRecord {
                    exchange_time: event.exchange_time_ns.and_then(|at| {
                        mm_core::joint::belief_qvi::model_time(policy.time_origin_ns, at).ok()
                    }),
                    trades: event.trades,
                    imbalance: event.imbalance,
                    ordinal: run.serial,
                };
                for scored in self
                    .incumbent
                    .iter_mut()
                    .chain(self.challenger.iter_mut().map(|c| &mut c.scored))
                {
                    scored.observe(record, batch.record_sequence);
                }
                if let Some(challenge) = self.challenger.as_mut() {
                    challenge
                        .incumbent_reference
                        .observe(record, batch.record_sequence);
                }
            }
        }
        // The oldest records leave. What remains of their run begins where
        // the last one that left ended, as a sequence observed from there.
        while self.held > policy.window_receipts {
            let Some(oldest) = self.runs.front_mut() else {
                break;
            };
            match oldest.events.pop_front() {
                Some(event) => {
                    oldest.start = event.end;
                    self.held -= 1;
                    for (count, seen) in self.aggressors.iter_mut().zip(event.aggressors()) {
                        *count -= u64::from(seen);
                    }
                }
                None => {
                    self.runs.pop_front();
                }
            }
        }
        while self.runs.len() > 1 && self.runs.front().is_some_and(|run| run.events.is_empty()) {
            self.runs.pop_front();
        }
        self.last_receive_ns = receive_ns;
        Ok(())
    }
    /// Reads the committed journal from the last position through `cut`.
    fn advance(
        &mut self,
        config: &ConfigFile,
        policy: &PublicLearning,
        spec: &crate::training_export::Spec,
        imbalance_axis: usize,
        cut: &CoreWatermark,
    ) -> Result<()> {
        let hash = mm_core::journal::parse_hex(&cut.chain_hash)
            .ok_or("invalid public learner WAL hash")?;
        let position = self.position.take();
        let mut wal_position = self.wal_position.take();
        let mut failure = None;
        let state = {
            let mut visit = |sequence: u64,
                             chain_hash: [u8; 32],
                             before: &State,
                             event: &Event,
                             after: &State|
             -> Result<()> {
                if let Event::EvidenceApplied {
                    frame, applied_ns, ..
                } = event
                    && let Some(batch) = TappedBatch::from_history(
                        &spec.schema,
                        before,
                        frame,
                        *applied_ns,
                        after,
                        (sequence, chain_hash),
                    )?
                    && let Err(reason) = self.consume(policy, spec, imbalance_axis, &batch)
                {
                    failure.get_or_insert(reason);
                }
                Ok(())
            };
            if let Some((sequence, previous, state)) = position {
                if sequence > cut.sequence {
                    return Err("public learner has already passed the published cut".into());
                }
                let (state, actual) = Engine::inspect_history_after_position(
                    &config.core_wal,
                    config.maximum_record_bytes,
                    Arc::unwrap_or_clone(state),
                    (sequence, previous),
                    cut.sequence,
                    &mut wal_position,
                    &mut visit,
                )?;
                if actual != hash {
                    return Err("public learner WAL chain diverged".into());
                }
                Arc::new(state)
            } else {
                Arc::new(Engine::inspect_history_through_position(
                    &config.core_wal,
                    config.maximum_record_bytes,
                    cut.sequence,
                    hash,
                    &mut wal_position,
                    &mut visit,
                )?)
            }
        };
        if let Some(reason) = failure {
            return Err(reason);
        }
        config.binding.check_state(&state)?;
        self.wal_position = wal_position;
        self.position = Some((cut.sequence, hash, state));
        Ok(())
    }
    /// The window as a fit reads it.
    fn window(&self) -> Vec<PublicRun> {
        self.runs
            .iter()
            .filter(|run| !run.events.is_empty())
            .map(|run| PublicRun {
                start: run.start,
                events: run.events.iter().copied().collect(),
            })
            .collect()
    }
    /// Reads the checkpoint and gives its state back what its encoding does
    /// not carry.
    fn restore(directory: &Path, checkpoint: &str) -> Result<(Self, Recovery)> {
        let saved = evidence_checkpoint::read_state::<Self>(directory, SNAPSHOT, checkpoint)?;
        let checkpoint_loaded = saved.is_some();
        let mut current = saved.unwrap_or_default();
        if let Some((_, _, state)) = &mut current.position {
            let [live, configured] = current.requests_ready.ok_or(
                "public learner checkpoint lacks the request budget readiness of its state",
            )?;
            let state = Arc::make_mut(state);
            state.requests.budget.ready = live;
            Arc::make_mut(&mut state.config).requests.budget.ready = configured;
        }
        for event in current.runs.iter().flat_map(|run| &run.events) {
            current.held += 1;
            for (count, seen) in current.aggressors.iter_mut().zip(event.aggressors()) {
                *count += u64::from(seen);
            }
        }
        let recovery = Recovery {
            checkpoint_loaded,
            wal_sequence: current.position.as_ref().map(|p| p.0),
            window_records: current.held,
            incumbent_parameters_sha256: current
                .incumbent
                .as_ref()
                .map(|s| s.candidate.parameters_sha256.clone()),
            challenger_parameters_sha256: current
                .challenger
                .as_ref()
                .map(|c| c.scored.candidate.parameters_sha256.clone()),
        };
        Ok((current, recovery))
    }
    fn save(&mut self, directory: &Path, checkpoint: &str, contract: &str) -> Result<()> {
        self.requests_ready = self.position.as_ref().map(|(_, _, state)| {
            [
                state.requests.budget.ready,
                state.config.requests.budget.ready,
            ]
        });
        evidence_checkpoint::publish_state(directory, SNAPSHOT, checkpoint, self)?;
        // The checkpoint holds the window, the gates and the scores through
        // the position: once it is durable nothing before the position is
        // read again, and the Trader may archive it.
        let bookmark = self
            .position
            .as_ref()
            .and_then(|(sequence, hash, _)| Some((*sequence, *hash, self.wal_position?)));
        learner::acknowledge(directory, contract, bookmark, None)
    }
    fn status(
        &self,
        directory: &Path,
        contract: &str,
        fit_running: bool,
        recovery: &Recovery,
    ) -> Result<()> {
        // The most frequent reasons only, so the status stays bounded.
        let mut breaks: Vec<(String, u64)> = self
            .gate
            .iter()
            .flat_map(|gate| gate.breaks().iter().map(|(reason, n)| (reason.clone(), *n)))
            .collect();
        breaks.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        breaks.truncate(16);
        publish_json(
            &directory.join(STATUS),
            &Status {
                recovery,
                contract,
                wal_sequence: self.position.as_ref().map(|p| p.0),
                wal_chain_sha256: self.position.as_ref().map(|p| mm_core::journal::hex(&p.1)),
                collected_records: self.collected,
                window_records: self.held as u64,
                window_runs: self.runs.len() as u64,
                window_breaks: breaks.into_iter().collect(),
                window_aggressor_events: self.aggressors,
                fit_running,
                fits_started: self.fits_started,
                fits_refused: self.fits_refused,
                promotions: self.promotions,
                rejections: self.rejections,
                last_refusal: &self.last_refusal,
                last_decision: &self.last_decision,
                candidate: self.incumbent.as_ref().map(|s| &s.candidate),
                candidate_online: self.incumbent.as_ref().map(|s| &s.filter.stats),
                candidate_online_failure: self.incumbent.as_ref().and_then(|s| s.failure.as_ref()),
                challenger: self.challenger.as_ref().map(|c| &c.scored.candidate),
                challenger_online: self.challenger.as_ref().map(|c| &c.scored.filter.stats),
                economic_qualification: "none: public market dynamics only; no own fill, queue, exit or wealth is identified here",
            },
        )
    }
}

/// Fits the law of a frozen window. Runs on its own thread.
fn fit(
    policy: &PublicLearning,
    contract: &str,
    instrument: &str,
    runs: Vec<PublicRun>,
    cut: CoreWatermark,
) -> Result<MarketCandidate> {
    let window_records = runs.iter().map(|run| run.events.len() as u64).sum();
    let window_sha256 = crate::hash(
        &serde_json::to_vec(&(WINDOW_FORMAT, policy.time_origin_ns, &runs))
            .map_err(|e| e.to_string())?,
    );
    let fitted = crate::release_builder::fit_public_market(
        &runs,
        policy.time_origin_ns,
        &policy.schema.trade_lots,
        policy.execution_latency_seconds,
        policy.holdout_fraction,
    )?;
    drop(runs);
    let fit = fitted.fit;
    let parameters = fit
        .parameters
        .clone()
        .ok_or_else(|| format!("public Hawkes fit: {} ({})", fit.status, fit.note))?;
    let (Some(held_out), Some(poisson)) = (
        fit.holdout_log_likelihood,
        fit.holdout_poisson_log_likelihood,
    ) else {
        return Err("public Hawkes fit has no held-out score".into());
    };
    if !(held_out.is_finite() && poisson.is_finite()) || held_out <= poisson {
        return Err(format!(
            "public Hawkes fit does not beat the Poisson baseline on its held-out events ({held_out:e} against {poisson:e} over {} events)",
            fit.holdout_events
        ));
    }
    Ok(MarketCandidate {
        version: CANDIDATE_VERSION,
        instrument: instrument.into(),
        learner_contract: contract.into(),
        time_origin_ns: policy.time_origin_ns,
        parameters_sha256: mm_core::joint::controller::fingerprint(&parameters)?,
        parameters,
        window_sha256,
        window_records,
        trained_through: cut,
        plan_sha256: fitted.plan_sha256,
        split_time: fitted.split_time,
        time_resolution: fitted.time_resolution,
        train_events: fit.train_events,
        holdout_events: fit.holdout_events,
        holdout_log_likelihood: held_out,
        holdout_poisson_log_likelihood: poisson,
        note: fit.note,
        caveats: vec![
            "A law of the public aggressor stream (intensity, excitation, decay, mark sizes) fitted on this instance's own committed evidence. It is not a ModelRelease and installs nothing.".into(),
            "Own-order queue position, fill, cancellation delay, markout and exit are not identified by public data and are absent, not assumed.".into(),
            "The window is the most recent accepted records of the Trader's committed Core WAL through `trained_through`, reduced to what the fit reads of each (receive and exchange event time, aggressor lots, depth imbalance, sequence boundaries); the journal is their audit. `window_sha256` is of that reduced window.".into(),
            "The held-out score is of the fitted window's later part; the prospective score is the online likelihood of records accepted after the fit.".into(),
        ],
    })
}

fn candidate_path(directory: &Path, candidate: &MarketCandidate) -> PathBuf {
    directory.join(format!(
        "market-candidate-{:020}-{}.json",
        candidate.trained_through.sequence,
        &candidate.parameters_sha256[..16]
    ))
}

/// The public market learner. Never returns while it is healthy; an error
/// ends this process and nothing else.
pub fn serve(config: &ConfigFile, poll: Duration) -> Result<()> {
    if poll.is_zero() {
        return Err("learner poll interval must be positive".into());
    }
    config.validate()?;
    let policy = config
        .public_learning
        .as_ref()
        .ok_or("missing public learning policy")?;
    let directory = &policy.directory;
    fs::create_dir_all(directory).map_err(|e| format!("{}: {e}", directory.display()))?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("learner.lock"))
        .map_err(|e| e.to_string())?;
    lock.try_lock()
        .map_err(|e| format!("learner state already in use: {e}"))?;
    lower_priority();
    let contract = identity(policy, &config.binding)?;
    let spec = policy.spec()?;
    let instrument = config.binding.contract.identity.instrument.clone();
    let imbalance_axis = spec
        .features
        .iter()
        .position(|feature| {
            matches!(
                feature,
                mm_core::joint::qvi_runtime::Feature::DepthImbalance { .. }
            )
        })
        .ok_or("public market window observes no depth imbalance")?;
    let checkpoint = checkpoint_identity(policy, &config.binding)?;
    let (mut current, recovery) = PublicState::restore(directory, &checkpoint)?;
    let mut running: Option<std::thread::JoinHandle<Result<MarketCandidate>>> = None;
    let mut saved_at = Instant::now();
    let mut status_at = Instant::now();
    let index = crate::daemon::state_dir(config).join("learning");
    current.status(directory, &contract, false, &recovery)?;
    let mut checkpoint_pending = false;
    let mut status_pending = false;
    loop {
        let mut changed = false;
        // A fit outcome or a decision between candidates is state that must
        // survive this process: it is checkpointed at once, not at the next
        // periodic save.
        let mut decided = false;
        if running.as_ref().is_some_and(|handle| handle.is_finished()) {
            let outcome = running
                .take()
                .expect("finished fit")
                .join()
                .unwrap_or_else(|_| Err("public market fit panicked".into()));
            match outcome {
                Ok(candidate) => {
                    publish_json(&candidate_path(directory, &candidate), &candidate)?;
                    let scored = Scored::new(candidate)?;
                    match &current.incumbent {
                        None => {
                            current.last_decision = Some(format!(
                                "first market candidate {} adopted at Core record {}",
                                scored.candidate.parameters_sha256,
                                scored.candidate.trained_through.sequence
                            ));
                            current.incumbent = Some(scored);
                            current.promotions += 1;
                        }
                        Some(incumbent) => {
                            current.challenger = Some(Challenge {
                                incumbent_reference: Scored::new(incumbent.candidate.clone())?,
                                collected_start: current.collected,
                                scored,
                            });
                        }
                    }
                    current.last_refusal = None;
                }
                Err(reason) => {
                    current.fits_refused += 1;
                    current.last_refusal = Some(reason);
                }
            }
            changed = true;
            decided = true;
        }
        if let Some(cut) = PendingIndex::published_cut(&index)? {
            if let Some((sequence, _, _)) = &current.position
                && *sequence > cut.sequence
            {
                return Err(format!(
                    "public learner checkpoint at WAL sequence {sequence} is ahead of the Trader's published sequence {}; verify both state directories before resuming",
                    cut.sequence
                ));
            }
            if let Some((sequence, hash, _)) = &current.position
                && *sequence == cut.sequence
                && mm_core::journal::hex(hash) != cut.chain_hash
            {
                return Err(
                    "public learner checkpoint and the published cut disagree at one WAL sequence"
                        .into(),
                );
            }
            if current.position.as_ref().is_none_or(|p| p.0 < cut.sequence) {
                current.advance(config, policy, &spec, imbalance_axis, &cut)?;
                changed = true;
            }
        }
        // A challenger is decided on the records both have seen since it
        // was fitted: neither was trained on them.
        if let Some(challenge) = current.challenger.take() {
            if current.collected.saturating_sub(challenge.collected_start) < policy.scoring_records
            {
                current.challenger = Some(challenge);
            } else {
                let reference = &challenge.incumbent_reference;
                let incumbent_gain = reference.log_likelihood();
                let challenger_gain = challenge.scored.log_likelihood();
                let scored_events: u64 = challenge
                    .scored
                    .filter
                    .stats
                    .channels
                    .iter()
                    .map(|c| c.events)
                    .sum();
                let usable = challenge.scored.failure.is_none()
                    && reference.failure.is_none()
                    && reference.filter.stats.unsupported_events == 0
                    && reference.filter.stats.watermark == challenge.scored.filter.stats.watermark
                    && reference.filter.stats.exposure_seconds == challenge.scored.filter.stats.exposure_seconds
                    && incumbent_gain.is_finite()
                    && scored_events > 0
                    && challenge.scored.filter.stats.unsupported_events == 0
                    && challenger_gain.is_finite();
                let verdict = format!(
                    "challenger {} against candidate {} on {} later scored events ({} unsupported): log-likelihood {challenger_gain:.3} against {incumbent_gain:.3}",
                    challenge.scored.candidate.parameters_sha256,
                    current
                        .incumbent
                        .as_ref()
                        .map_or("none", |s| s.candidate.parameters_sha256.as_str()),
                    scored_events,
                    challenge.scored.filter.stats.unsupported_events,
                );
                if usable && challenger_gain > incumbent_gain {
                    current.incumbent = Some(challenge.scored);
                    current.promotions += 1;
                    current.last_decision = Some(format!("replaced: {verdict}"));
                } else {
                    current.rejections += 1;
                    current.last_decision = Some(format!("kept the candidate: {verdict}"));
                }
                changed = true;
                decided = true;
            }
        }
        // The same necessary condition as the lifecycle: the physical fit
        // returns no law with fewer events than this.
        let [buys, sells] = current.aggressors;
        if running.is_none()
            && current.challenger.is_none()
            && current.collected >= current.fitted_at.saturating_add(policy.minimum_records)
            && buys >= 2
            && sells >= 2
            && buys + sells >= 8
            && let Some((sequence, hash)) = current.position.as_ref().map(|p| (p.0, p.1))
        {
            let runs = current.window();
            let cut = CoreWatermark {
                sequence,
                chain_hash: mm_core::journal::hex(&hash),
            };
            let (policy, contract, instrument) =
                (policy.clone(), contract.clone(), instrument.clone());
            running = Some(
                std::thread::Builder::new()
                    .name("public-market-fit".into())
                    .spawn(move || {
                        lower_priority();
                        fit(&policy, &contract, &instrument, runs, cut)
                    })
                    .map_err(|e| e.to_string())?,
            );
            current.fitted_at = current.collected;
            current.fits_started += 1;
            changed = true;
            // The cut the fit was started on: a restart must not start it
            // again from an earlier window.
            decided = true;
        }
        checkpoint_pending |= changed;
        status_pending |= changed;
        if decided || (checkpoint_pending && saved_at.elapsed() >= poll) {
            current.save(directory, &checkpoint, &contract)?;
            checkpoint_pending = false;
            saved_at = Instant::now();
        }
        // The Trader publishes a cut every second: the status follows the
        // decisions at once and the position at its own pace.
        if decided || (status_pending && status_at.elapsed() >= STATUS_INTERVAL) {
            current.status(directory, &contract, running.is_some(), &recovery)?;
            status_pending = false;
            status_at = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}
