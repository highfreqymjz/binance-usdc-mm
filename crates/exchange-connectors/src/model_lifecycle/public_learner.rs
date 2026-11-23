//! Public market learning: the Learning Core on public evidence alone.
//!
//! It follows the Trader's committed Core WAL (read-only, by sequence, chain
//! hash and physical read position), rebuilds the public observation window
//! from it, fits the physical-time Hawkes law of the aggressor stream with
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
};
use mm_core::joint::{hawkes::Parameters, online::OnlineFilter};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    time::{Duration, Instant},
};

const SNAPSHOT: &str = "public-window-v1.json.gz";
const STATUS: &str = "public-learner.json";
const CANDIDATE_VERSION: u32 = 1;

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
    /// Receipts one window generation holds.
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
    /// The window the law was fitted on and the Core WAL cut it ends at.
    pub dataset_sha256: String,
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
    incumbent_start: f64,
    collected_start: u64,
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
    window: Window,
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
struct Status<'a> {
    contract: &'a str,
    wal_sequence: Option<u64>,
    wal_chain_sha256: Option<String>,
    collected_records: u64,
    window_records: u64,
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
    let directory = path.parent().ok_or("public learner path has no directory")?;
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
    /// Takes one committed public batch into the window and scores it.
    fn consume(
        &mut self,
        policy: &PublicLearning,
        spec: &crate::training_export::Spec,
        batch: &TappedBatch,
    ) -> Result<()> {
        let state = &batch.applied_state;
        if state.orders.values().any(|o| !o.order.terminal)
            || batch.frame.source.starts_with("private/")
        {
            if let Some(current) = &mut self.window.current {
                current.end("own_order_flow");
            }
            return Ok(());
        }
        let capacity = crate::training_export::MAXIMUM_DATASET_WIRE_BYTES / 3;
        if self.window.current.is_none() {
            self.window.current = Some(Assembler::with_capacity(spec.clone(), capacity)?);
        }
        if self
            .window
            .current
            .as_ref()
            .is_some_and(|current| current.receipt_count() >= policy.window_receipts)
        {
            // The generation is full: close it and start the next. Their
            // sequence ordinals start over, so a covered interval ends.
            self.window.rotate(
                "window_generation_full",
                capacity,
                capacity,
                policy.window_receipts,
            )?;
            for scored in self
                .incumbent
                .iter_mut()
                .chain(self.challenger.iter_mut().map(|c| &mut c.scored))
            {
                scored.ordinal = None;
            }
        }
        let receive_ns = batch.frame.receive_ns;
        let current = self
            .window
            .current
            .as_mut()
            .ok_or("public window was not opened")?;
        if receive_ns < self.last_receive_ns {
            current.end("receive_clock_regressed");
        }
        let before = current.records();
        // The Core journal holds no original wire bytes: canonical identity.
        match current.push(state, batch, batch.apply_ns, None) {
            Ok(()) => {
                let accepted = current.records() - before;
                self.collected = self.collected.saturating_add(accepted);
                if accepted > 0
                    && let Some(record) = current.last_accepted()
                {
                    if let Some(incumbent) = &mut self.incumbent {
                        incumbent.observe(record, batch.record_sequence);
                    }
                    if let Some(challenge) = &mut self.challenger {
                        challenge.scored.observe(record, batch.record_sequence);
                    }
                }
            }
            Err(reason) => current.end(&format!("rejected batch: {reason}")),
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
        cut: &CoreWatermark,
    ) -> Result<()> {
        let hash =
            mm_core::journal::parse_hex(&cut.chain_hash).ok_or("invalid public learner WAL hash")?;
        let position = self.position.take();
        let mut wal_position = self.wal_position.take();
        let mut failure = None;
        let state = {
            let mut visit = |sequence: u64,
                             chain_hash: [u8; 32],
                             _position: mm_core::journal::ReadPosition,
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
                    && let Err(reason) = self.consume(policy, spec, &batch)
                {
                    failure.get_or_insert(reason);
                }
                Ok(())
            };
            if let Some((sequence, previous, state)) = position {
                if sequence > cut.sequence {
                    return Err("public learner has already passed the published cut".into());
                }
                let (state, actual) = Engine::inspect_history_after_bookmarks(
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
                Arc::new(Engine::inspect_history_through_bookmarks(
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
    /// Reads the checkpoint and gives its state back what its encoding does
    /// not carry.
    fn restore(directory: &Path, contract: &str) -> Result<Self> {
        let mut current: Self =
            evidence_checkpoint::read_state(directory, SNAPSHOT, contract)?.unwrap_or_default();
        if let Some((_, _, state)) = &mut current.position {
            let [live, configured] = current
                .requests_ready
                .ok_or("public learner checkpoint lacks the request budget readiness of its state")?;
            let state = Arc::make_mut(state);
            state.requests.budget.ready = live;
            Arc::make_mut(&mut state.config).requests.budget.ready = configured;
        }
        Ok(current)
    }
    fn save(&mut self, directory: &Path, contract: &str) -> Result<()> {
        self.requests_ready = self.position.as_ref().map(|(_, _, state)| {
            [
                state.requests.budget.ready,
                state.config.requests.budget.ready,
            ]
        });
        evidence_checkpoint::publish_state(directory, SNAPSHOT, contract, self)?;
        // Only after the checkpoint is durable may the Trader archive what
        // it covers: the window is in the checkpoint, not re-read.
        let bookmark = self
            .position
            .as_ref()
            .and_then(|(sequence, hash, _)| Some((*sequence, *hash, self.wal_position?)));
        learner::acknowledge(directory, contract, bookmark, None)
    }
    fn status(&self, directory: &Path, contract: &str, fit_running: bool) -> Result<()> {
        publish_json(
            &directory.join(STATUS),
            &Status {
                contract,
                wal_sequence: self.position.as_ref().map(|p| p.0),
                wal_chain_sha256: self.position.as_ref().map(|p| mm_core::journal::hex(&p.1)),
                collected_records: self.collected,
                window_records: self.window.records(),
                window_breaks: self.window.breaks(),
                window_aggressor_events: self.window.aggressor_events(),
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
    generations: Vec<Arc<Assembler>>,
    spec: &crate::training_export::Spec,
    cut: CoreWatermark,
) -> Result<MarketCandidate> {
    let dataset = Assembler::window_dataset(
        &generations,
        instrument,
        (spec.prior_time, spec.initial.clone()),
        vec![
            "public window rebuilt from the Trader's committed Core WAL; canonical identity only, no original wire bytes".into(),
            "model clock is integer receipt time minus the fixed time origin; the Hawkes fit reads the exchange event clock".into(),
            "public market dynamics only: no own-order flow, fill, queue, exit or wealth is observed or implied".into(),
        ],
    )?;
    drop(generations);
    let dataset_sha256 = crate::release_calibration::prepare_live_window(&dataset)?;
    let fitted = crate::release_builder::fit_public_market(
        &dataset,
        &policy.schema.trade_lots,
        policy.execution_latency_seconds,
        policy.holdout_fraction,
    )?;
    let fit = fitted.fit;
    let parameters = fit
        .parameters
        .clone()
        .ok_or_else(|| format!("public Hawkes fit: {} ({})", fit.status, fit.note))?;
    let (Some(held_out), Some(poisson)) =
        (fit.holdout_log_likelihood, fit.holdout_poisson_log_likelihood)
    else {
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
        dataset_sha256,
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
    let mut current = PublicState::restore(directory, &contract)?;
    let mut running: Option<std::thread::JoinHandle<Result<MarketCandidate>>> = None;
    let mut saved_at = Instant::now();
    let index = crate::daemon::state_dir(config).join("learning");
    current.status(directory, &contract, false)?;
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
                                incumbent_start: incumbent.log_likelihood(),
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
            if let Some((sequence, hash, _)) = &current.position
                && *sequence == cut.sequence
                && mm_core::journal::hex(hash) != cut.chain_hash
            {
                return Err("public learner checkpoint and the published cut disagree at one WAL sequence".into());
            }
            if current.position.as_ref().is_none_or(|p| p.0 < cut.sequence) {
                current.advance(config, policy, &spec, &cut)?;
                changed = true;
            }
        }
        // A challenger is decided on the records both have seen since it
        // was fitted: neither was trained on them.
        if let Some(challenge) = current.challenger.take() {
            if current.collected.saturating_sub(challenge.collected_start) < policy.scoring_records {
                current.challenger = Some(challenge);
            } else {
                let incumbent_gain = current
                    .incumbent
                    .as_ref()
                    .map_or(f64::NEG_INFINITY, |s| s.log_likelihood() - challenge.incumbent_start);
                let challenger_gain = challenge.scored.log_likelihood();
                let scored_events: u64 =
                    challenge.scored.filter.stats.channels.iter().map(|c| c.events).sum();
                let usable = challenge.scored.failure.is_none()
                    && scored_events > 0
                    && challenger_gain.is_finite();
                let verdict = format!(
                    "challenger {} against candidate {} on {} later events: log-likelihood {challenger_gain:.3} against {incumbent_gain:.3}",
                    challenge.scored.candidate.parameters_sha256,
                    current.incumbent.as_ref().map_or("none", |s| s.candidate.parameters_sha256.as_str()),
                    scored_events,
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
        let [buys, sells] = current.window.aggressor_events();
        if running.is_none()
            && current.challenger.is_none()
            && current.collected >= current.fitted_at.saturating_add(policy.minimum_records)
            && buys >= 2
            && sells >= 2
            && buys + sells >= 8
            && let Some((sequence, hash, _)) = &current.position
        {
            let capacity = crate::training_export::MAXIMUM_DATASET_WIRE_BYTES / 3;
            current.window.rotate(
                "fit_cut",
                capacity,
                capacity.saturating_mul(2),
                policy.window_receipts.saturating_mul(2),
            )?;
            for scored in current
                .incumbent
                .iter_mut()
                .chain(current.challenger.iter_mut().map(|c| &mut c.scored))
            {
                scored.ordinal = None;
            }
            let generations = current.window.closed.clone();
            let cut = CoreWatermark {
                sequence: *sequence,
                chain_hash: mm_core::journal::hex(hash),
            };
            let (policy, contract, instrument, spec) =
                (policy.clone(), contract.clone(), instrument.clone(), spec.clone());
            running = Some(
                std::thread::Builder::new()
                    .name("public-market-fit".into())
                    .spawn(move || {
                        lower_priority();
                        fit(&policy, &contract, &instrument, generations, &spec, cut)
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
        if decided || (changed && saved_at.elapsed() >= poll) {
            current.save(directory, &contract)?;
            saved_at = Instant::now();
        }
        if changed {
            current.status(directory, &contract, running.is_some())?;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}
