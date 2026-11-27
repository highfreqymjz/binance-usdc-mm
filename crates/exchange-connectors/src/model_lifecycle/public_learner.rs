//! Public market learning from committed public observations.
//!
//! A bounded initial window supplies the warmup law. Subsequent observations
//! update its parameters incrementally. Frozen challengers and incumbents are
//! scored on the same later observations before promotion. The resulting
//! market candidate carries no own-order or economic qualification.
use super::*;
use crate::{
    daemon::ConfigFile,
    learning_store::{CoreWatermark, PendingIndex},
    training_export::{PublicEvent, PublicRun},
};
use mm_core::{
    joint::{hawkes::Parameters, online::OnlineFilter},
    journal::ReadPosition,
};
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    time::{Duration, Instant},
};

const SNAPSHOT: &str = "public-state-v6.json.gz";
const WINDOW_FORMAT: &str = "public-runs-v3";
const STATUS: &str = "public-learner.json";
const COMMITTED: &str = "public-committed.json";
const STATUS_INTERVAL: Duration = Duration::from_secs(5);
const CANDIDATE_VERSION: u32 = 14;
const ONLINE_CLOCK: &str = "local-monotonic-receive-time";

struct VerifiedLineage {
    release: Option<ReadPosition>,
    checkpoint: ReadPosition,
}

/// Verify the evidence cuts against the chain from the earliest retained
/// training bookmark through the requested checkpoint.
fn verify_candidate_lineage(
    wal: &Path,
    maximum_record_bytes: usize,
    candidates: &[&MarketCandidate],
    checkpoint_cut: &CoreWatermark,
    release_cut: Option<&CoreWatermark>,
    verified_prefix: Option<(&CoreWatermark, ReadPosition)>,
) -> Result<Option<VerifiedLineage>> {
    let mut evidence_cuts = Vec::new();
    for candidate in candidates {
        evidence_cuts.push((&candidate.trained_through, Some(candidate.training_position)));
        if let CandidateEvidence::Online { seed_cut, seed_position, .. } = &candidate.evidence {
            evidence_cuts.push((seed_cut, Some(*seed_position)));
        }
        if let Some(prospective) = &candidate.prospective {
            evidence_cuts.push((&prospective.scored_through, None));
        }
    }
    if evidence_cuts.is_empty() {
        return Ok(None);
    }
    if evidence_cuts
        .iter()
        .any(|(cut, _)| cut.sequence > checkpoint_cut.sequence)
    {
        return Err("candidate evidence is ahead of the checkpoint".into());
    }
    if let Some(cut) = release_cut {
        if evidence_cuts.iter().any(|(evidence, _)| evidence.sequence > cut.sequence) {
            return Err("public candidate evidence is ahead of the release cut".into());
        }
        evidence_cuts.push((cut, None));
    }
    evidence_cuts.push((checkpoint_cut, None));
    if let Some((prefix, position)) = verified_prefix {
        // Candidate evidence in this prefix was verified against the same
        // candidate identity by a prior build. Recheck both requested cuts.
        evidence_cuts.retain(|(cut, _)| cut.sequence >= prefix.sequence);
        evidence_cuts.push((prefix, Some(position)));
    }
    evidence_cuts.sort_unstable_by_key(|(cut, position)| (cut.sequence, position.is_none()));
    let mut cuts = evidence_cuts.into_iter();
    let (anchor, position) = cuts.next().ok_or("candidate lineage has no training cut")?;
    let anchor_hash = mm_core::journal::parse_hex(&anchor.chain_hash)
        .ok_or("invalid candidate WAL hash")?;
    let mut reader = mm_core::journal::Journal::reader_after_position(
        wal,
        maximum_record_bytes,
        position.ok_or("candidate lineage lacks its training bookmark")?,
        (anchor.sequence, anchor_hash),
    )?;
    let mut sequence = anchor.sequence;
    let mut release_position = release_cut
        .filter(|cut| *cut == anchor)
        .map(|_| reader.position());
    let mut checkpoint_position = (checkpoint_cut == anchor).then(|| reader.position());
    for (cut, bookmark) in cuts {
        let expected_hash = mm_core::journal::parse_hex(&cut.chain_hash)
            .ok_or("invalid candidate WAL hash")?;
        while sequence < cut.sequence {
            if !reader.verify_successor()? {
                return Err("candidate WAL ancestry ends before its evidence cut".into());
            }
            sequence = reader.head().0 - 1;
        }
        if reader.head().1 != expected_hash {
            return Err("candidate WAL cut does not match the retained chain".into());
        }
        let reached_position = reader.position();
        if bookmark.is_some_and(|bookmark| !bookmark.same_cut(reached_position)) {
            return Err("candidate WAL bookmark does not match the retained frame".into());
        }
        if release_cut == Some(cut) {
            release_position = Some(reached_position);
        }
        if checkpoint_cut == cut {
            checkpoint_position = Some(reached_position);
        }
    }
    Ok(Some(VerifiedLineage {
        release: release_position,
        checkpoint: checkpoint_position.ok_or("candidate lineage did not reach its checkpoint")?,
    }))
}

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
    pub(crate) fn validate_lifecycle(&self, lifecycle: &Policy) -> Result<()> {
        let seed: SeedRequest = serde_json::from_value(lifecycle.mandate.clone())
            .map_err(|e| format!("lifecycle mandate (seed fields): {e}"))?;
        let market_bounds = |support: &mm_core::contracts::SupportDomain| {
            (
                support.minimum_spread_ticks,
                support.maximum_spread_ticks,
                support.minimum_reference,
                support.maximum_reference,
                support.minimum_official_mark,
                support.maximum_official_mark,
            )
        };
        if seed.time_origin_ns != self.time_origin_ns
            || lifecycle.schema()? != self.schema
            || seed.imbalance_levels != self.imbalance_levels
            || seed.maximum_market_age_ns != self.maximum_market_age_ns
            || lifecycle.execution_latency_seconds != self.execution_latency_seconds
            || market_bounds(&seed.support) != market_bounds(&self.support)
        {
            return Err("public learner and model lifecycle have different observation contracts".into());
        }
        Ok(())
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
        "public-market-checkpoint-v11",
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
    pub trained_through: CoreWatermark,
    pub training_position: ReadPosition,
    pub evidence: CandidateEvidence,
    pub prospective: Option<ProspectiveEvidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProspectiveEvidence {
    pub reference_parameters_sha256: String,
    /// Frozen incumbent law scored on the subsequent observations.
    pub reference_parameters: Parameters,
    pub scored_through: CoreWatermark,
    pub last_observation_sequence: u64,
    pub scoring_origin_time: f64,
    pub records: u64,
    pub events: u64,
    pub exposure_seconds: f64,
    /// Mean and standard error of prospective superposed compensator increments.
    /// Absent when timestamps cannot resolve individual event times.
    pub rescaled_mean: Option<(f64, f64)>,
    pub rescaled_samples: u64,
    pub candidate_log_likelihood: f64,
    pub reference_log_likelihood: f64,
    pub poisson_parameters_sha256: String,
    /// Frozen training-count baseline scored on the same observations.
    pub poisson_parameters: Parameters,
    /// Counts and exposure used to fit the frozen Poisson baseline.
    pub poisson_training_events: Vec<u64>,
    pub poisson_training_exposure: f64,
    pub poisson_log_likelihood: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", deny_unknown_fields)]
pub enum CandidateEvidence {
    Warmup {
        window_sha256: String,
        window_records: u64,
        plan_sha256: String,
        split_time: f64,
        holdout_exposure_seconds: f64,
        time_resolution: f64,
        train_events: usize,
        holdout_events: usize,
        holdout_log_likelihood: f64,
        holdout_poisson_log_likelihood: f64,
        holdout_rescaled_mean: f64,
        holdout_rescaled_standard_error: f64,
        holdout_rescaled_samples: usize,
        note: String,
    },
    Online {
        seed_parameters_sha256: String,
        /// Frozen law from which the incremental estimator started.
        seed_parameters: Parameters,
        seed_cut: CoreWatermark,
        seed_position: ReadPosition,
        updates: u64,
        exposure_seconds: f64,
    },
}

/// A candidate and its prospective score: the online likelihood of every
/// record accepted since it was fitted.
#[derive(Serialize, Deserialize)]
struct Scored {
    candidate: MarketCandidate,
    filter: OnlineFilter,
    ordinal: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_sampled_trade_ns: Option<u64>,
    failure: Option<String>,
}
impl Scored {
    fn prospective(candidate: MarketCandidate, seed: &Scored) -> Result<Self> {
        let filter = seed
            .filter
            .prospective_from(&candidate.parameters, ONLINE_CLOCK)?;
        Ok(Self {
            candidate,
            filter,
            ordinal: seed.ordinal,
            last_sampled_trade_ns: seed.last_sampled_trade_ns,
            failure: None,
        })
    }
    fn observe(
        &mut self,
        record: &PublicEvent,
        ordinal: u64,
        watermark: u64,
        mut learned: Option<&mut Parameters>,
    ) {
        if self.failure.is_some() {
            return;
        }
        if self.ordinal != Some(ordinal) {
            if let Some(parameters) = learned.as_deref_mut()
                && let Err(reason) = self.filter.finish_learning_interval(parameters)
            {
                self.failure = Some(reason);
                return;
            }
            self.filter.interrupt();
            self.ordinal = Some(ordinal);
            self.last_sampled_trade_ns = None;
        }
        let time = record.end;
        let law = &self.candidate.parameters;
        let event = if let Some(trade) = record.trade {
            if record.sampled_receive_ns.is_none_or(|sampled_ns| {
                self.last_sampled_trade_ns.is_some_and(|previous| previous >= sampled_ns)
            }) {
                self.filter.stats.rescaling.unresolved_times = true;
            }
            // Older WAL records can lack a pre-sort sample. Preserve the
            // known clock bound across them within this coverage run.
            self.last_sampled_trade_ns = self.last_sampled_trade_ns.max(record.sampled_receive_ns);
            let kind = match trade.hawkes_kind() {
                Ok(kind) => kind,
                Err(reason) => {
                    self.failure = Some(reason);
                    return;
                }
            };
            let Some(channel) = law.channels.iter().position(|c| c.kind == kind) else {
                self.failure = Some(format!("online Hawkes law lacks observed trade channel {kind:?}"));
                return;
            };
            Some((channel, trade.lots))
        } else {
            None
        };
        let events = event.as_slice();
        let covariates = record.imbalance.map(|x| [x]);
        if let Some(parameters) = learned
            && let Err(reason) = self
                .filter
                .collect_learning_events(parameters, time, events)
        {
            self.failure = Some(reason);
            return;
        }
        if let Err(reason) = self.filter.observe(
            law,
            time,
            events,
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
    poisson_reference: Scored,
    collected_start: u64,
    scoring_origin_time: f64,
    /// Training counts used to freeze the independent Poisson comparison.
    poisson_training_events: Vec<u64>,
    poisson_training_exposure: f64,
}

/// One uninterrupted observed sequence in the window. `serial` names it
/// to the scores: a record of another run is not a continuation.
#[derive(Serialize, Deserialize)]
struct Run {
    serial: u64,
    start: f64,
    #[serde(default)]
    start_imbalance: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_sampled_trade_ns: Option<u64>,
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
    /// Frozen warmup law supplies predictable coordinates while parameters evolve.
    trainer: Option<(Scored, Parameters)>,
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

/// The incumbent named by a durable public learner checkpoint. Candidate
/// files can also contain challengers and are not promotion records.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Committed {
    checkpoint_identity: String,
    learner_contract: String,
    checkpoint_cut: Option<CoreWatermark>,
    incumbent: Option<MarketCandidate>,
}

impl Committed {
    pub(super) fn read(policy: &PublicLearning) -> Result<Self> {
        learner::read(&policy.directory.join(COMMITTED))?
            .ok_or_else(|| "awaiting a committed public learner publication".into())
    }

    pub(super) fn retention_floor(&self) -> Result<u64> {
        let candidate = self.incumbent.as_ref()
            .ok_or("awaiting a qualified public market candidate")?;
        let trained = candidate.trained_through.sequence;
        Ok(match &candidate.evidence {
            CandidateEvidence::Warmup { .. } => trained,
            CandidateEvidence::Online { seed_cut, .. } => trained.min(seed_cut.sequence),
        })
    }

    pub(super) fn check_request(
        &self,
        policy: &PublicLearning,
        binding: &Binding,
        cut: &CoreWatermark,
    ) -> Result<()> {
        if self.checkpoint_identity != checkpoint_identity(policy, binding)?
            || self.learner_contract != identity(policy, binding)?
        {
            return Err("public learner publication does not match the configured contract".into());
        }
        let candidate = self.incumbent.as_ref().ok_or("awaiting a qualified public market candidate")?;
        let checkpoint = self.checkpoint_cut.as_ref().ok_or("public incumbent has no committed WAL cut")?;
        let latest = candidate.prospective.as_ref().map_or(
            candidate.trained_through.sequence,
            |evidence| evidence.scored_through.sequence.max(candidate.trained_through.sequence),
        );
        if latest > cut.sequence || latest > checkpoint.sequence {
            return Err("public candidate evidence is ahead of the release or checkpoint cut".into());
        }
        Ok(())
    }
}

pub(super) struct VerifiedReleaseCut {
    candidate_sha256: String,
    release: (CoreWatermark, ReadPosition),
    checkpoint: (CoreWatermark, ReadPosition),
}

/// Inputs frozen with a lifecycle build request.
pub(super) struct ReleaseSource {
    pub policy: PublicLearning,
    pub wal: PathBuf,
    pub maximum_record_bytes: usize,
    pub cut: CoreWatermark,
    pub published: Committed,
    pub verified: Arc<std::sync::Mutex<Option<VerifiedReleaseCut>>>,
}

impl ReleaseSource {
    pub(super) fn candidate(self, binding: &Binding) -> Result<MarketCandidate> {
        let policy = &self.policy;
        let published = self.published;
        published.check_request(policy, binding, &self.cut)?;
        let candidate = published.incumbent.ok_or("awaiting a qualified public market candidate")?;
        let checkpoint = published.checkpoint_cut.ok_or("public incumbent has no committed WAL cut")?;
        candidate.parameters.validate(0.0, 10000)?;
        if candidate.version != CANDIDATE_VERSION
            || candidate.learner_contract != published.learner_contract
            || candidate.instrument != binding.contract.identity.instrument
            || candidate.time_origin_ns != policy.time_origin_ns
            || mm_core::joint::controller::fingerprint(&candidate.parameters)? != candidate.parameters_sha256
            || matches!((&candidate.evidence, &candidate.prospective),
                (CandidateEvidence::Online { .. }, None) | (CandidateEvidence::Warmup { .. }, Some(_)))
        {
            return Err("committed public market candidate has inconsistent identity or evidence".into());
        }
        let candidate_sha256 = mm_core::joint::controller::fingerprint(&candidate)?;
        let mut verified = self.verified.lock().map_err(|_| "public release WAL verifier was poisoned")?;
        let prefix = verified.as_ref()
            .filter(|known| known.candidate_sha256 == candidate_sha256)
            .and_then(|known| {
                [&known.release, &known.checkpoint].into_iter()
                    .filter(|(cut, _)| {
                        cut.sequence <= self.cut.sequence && cut.sequence <= checkpoint.sequence
                    })
                    .max_by_key(|(cut, _)| cut.sequence)
            })
            .map(|(cut, position)| (cut, *position));
        let lineage = verify_candidate_lineage(
            &self.wal,
            self.maximum_record_bytes,
            &[&candidate],
            &checkpoint,
            Some(&self.cut),
            prefix,
        )?.ok_or("public release verification ended without its WAL lineage")?;
        *verified = Some(VerifiedReleaseCut {
            candidate_sha256,
            release: (self.cut, lineage.release.ok_or("public release WAL bookmark is absent")?),
            checkpoint: (checkpoint, lineage.checkpoint),
        });
        Ok(candidate)
    }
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
    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    let mut buffered = std::io::BufWriter::with_capacity(1 << 16, file);
    serde_json::to_writer(&mut buffered, value).map_err(|e| e.to_string())?;
    let file = buffered.into_inner().map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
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
        // Private order reports are consumed by the own-order learner. They
        // do not interrupt the public market stream or its exposure.
        if batch.frame.source.starts_with("private/") {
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
        let lot = state.config.contract.units().lot;
        for piece in gate.take_public(imbalance_axis, &batch.frame, lot)? {
            if !(piece.continues && !self.runs.is_empty()) {
                // A run that never held a record leaves nothing behind.
                if self.runs.back().is_some_and(|run| run.events.is_empty()) {
                    self.runs.pop_back();
                }
                self.run_serial += 1;
                self.runs.push_back(Run {
                    serial: self.run_serial,
                    start: piece.start,
                    start_imbalance: None,
                    start_sampled_trade_ns: None,
                    events: Default::default(),
                });
            }
            let run = self
                .runs
                .back_mut()
                .ok_or("public window has no open run")?;
            for event in piece.events {
                self.held += 1;
                for (count, observed) in self.aggressors.iter_mut().zip(event.aggressor_counts()) {
                    *count += observed;
                }
                self.collected = self.collected.saturating_add(1);
                let ordinal = run.serial;
                for scored in self
                    .incumbent
                    .iter_mut()
                    .chain(self.challenger.iter_mut().map(|c| &mut c.scored))
                {
                    scored.observe(&event, ordinal, batch.record_sequence, None);
                }
                if let Some((seed, learned)) = &mut self.trainer {
                    seed.observe(&event, ordinal, batch.record_sequence, Some(learned));
                    if let Some(reason) = &seed.failure {
                        return Err(reason.clone());
                    }
                }
                if let Some(challenge) = self.challenger.as_mut() {
                    challenge
                        .incumbent_reference
                        .observe(&event, ordinal, batch.record_sequence, None);
                    challenge
                        .poisson_reference
                        .observe(&event, ordinal, batch.record_sequence, None);
                }
                run.events.push_back(event);
            }
        }
        // The oldest records leave. What remains of their run begins where
        // the last one that left ended, as a sequence observed from there.
        let retained = if self.incumbent.is_some() {
            1
        } else {
            policy.window_receipts
        };
        while self.held > retained {
            let Some(oldest) = self.runs.front_mut() else {
                break;
            };
            match oldest.events.pop_front() {
                Some(event) => {
                    oldest.start = event.end;
                    oldest.start_imbalance = event.imbalance.or(oldest.start_imbalance);
                    if event.trade.is_some() {
                        oldest.start_sampled_trade_ns =
                            oldest.start_sampled_trade_ns.max(event.sampled_receive_ns);
                    }
                    self.held -= 1;
                    for (count, observed) in self.aggressors.iter_mut().zip(event.aggressor_counts()) {
                        *count -= observed;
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
                             _,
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
                    Some(hash),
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
                start_imbalance: run.start_imbalance,
                start_sampled_trade_ns: run.start_sampled_trade_ns,
                events: run.events.iter().cloned().collect(),
            })
            .collect()
    }
    /// Reads the checkpoint and gives its state back what its encoding does
    /// not carry.
    fn restore(
        directory: &Path,
        checkpoint: &str,
        contract: &str,
        instrument: &str,
        time_origin_ns: u64,
    ) -> Result<(Self, Recovery)> {
        let saved = evidence_checkpoint::read_state::<Self>(directory, SNAPSHOT, checkpoint)?;
        let checkpoint_loaded = saved.is_some();
        let mut current = saved.unwrap_or_default();
        if let Some((_, _, state)) = &mut current.position {
            let readiness = current.requests_ready.ok_or(
                "public learner checkpoint lacks the request budget readiness of its state",
            )?;
            learner::restore_replay_request_readiness(Arc::make_mut(state), readiness);
        }
        for run in &current.runs {
            if !run.start.is_finite()
                || run.start < 0.0
                || run.start_imbalance.is_some_and(|value| !value.is_finite())
                || run.start_sampled_trade_ns.is_some_and(|sample|
                    mm_core::joint::belief_qvi::model_time(time_origin_ns, sample)
                        .is_ok_and(|time| time > run.start))
            {
                return Err("invalid public checkpoint run boundary".into());
            }
            let mut previous = run.start;
            for event in &run.events {
                let time = mm_core::joint::belief_qvi::model_time(time_origin_ns, event.receive_ns)?;
                if time != event.end
                    || event.end < previous
                    || event.imbalance.is_some_and(|value| !value.is_finite())
                    || event.sampled_receive_ns.is_some_and(|sampled| sampled > event.receive_ns)
                    || event.trade.is_some_and(|trade| {
                        !matches!(trade.side, -1 | 1)
                            || trade.price_atoms <= 0
                            || trade.lots <= 0
                    })
                {
                    return Err("public checkpoint window contains an invalid receipt or native mark".into());
                }
                previous = event.end;
                current.held += 1;
                for (count, observed) in current.aggressors.iter_mut().zip(event.aggressor_counts()) {
                    *count += observed;
                }
            }
        }
        if let Some((sequence, position_hash, _)) = &current.position {
            for (scored, is_poisson_reference) in current
                .incumbent
                .iter()
                .map(|scored| (scored, false))
                .chain(current.challenger.iter().flat_map(|c| {
                    [
                        (&c.scored, false),
                        (&c.incumbent_reference, false),
                        (&c.poisson_reference, true),
                    ]
                }))
                .chain(current.trainer.iter().map(|(scored, _)| (scored, false)))
            {
                scored.candidate.parameters.validate(0.0, 10000)?;
                if scored.candidate.parameters_sha256
                    != mm_core::joint::controller::fingerprint(&scored.candidate.parameters)?
                    || scored.candidate.trained_through.sequence > *sequence
                    || mm_core::journal::parse_hex(&scored.candidate.trained_through.chain_hash)
                        .is_none()
                    || (scored.candidate.trained_through.sequence == *sequence
                        && scored.candidate.trained_through.chain_hash
                            != mm_core::journal::hex(position_hash))
                    || scored.candidate.instrument != instrument
                    || scored.candidate.learner_contract != contract
                    || scored.candidate.time_origin_ns != time_origin_ns
                {
                    return Err("public learner candidate identity or cut mismatch".into());
                }
                if scored.candidate.version != CANDIDATE_VERSION {
                    return Err("unsupported public candidate version".into());
                }
                if let CandidateEvidence::Warmup {
                    window_sha256,
                    window_records,
                    plan_sha256,
                    split_time,
                    holdout_exposure_seconds,
                    time_resolution,
                    train_events,
                    holdout_events,
                    holdout_log_likelihood,
                    holdout_poisson_log_likelihood,
                    holdout_rescaled_mean,
                    holdout_rescaled_standard_error,
                    holdout_rescaled_samples,
                    ..
                } = &scored.candidate.evidence
                {
                    if mm_core::journal::parse_hex(window_sha256).is_none()
                        || mm_core::journal::parse_hex(plan_sha256).is_none()
                        || *window_records == 0
                        || !split_time.is_finite()
                        || !holdout_exposure_seconds.is_finite()
                        || *holdout_exposure_seconds <= 0.0
                        || !time_resolution.is_finite()
                        || *time_resolution <= 0.0
                        || *train_events == 0
                        || *holdout_events == 0
                        || !holdout_log_likelihood.is_finite()
                        || !holdout_poisson_log_likelihood.is_finite()
                        || holdout_log_likelihood <= holdout_poisson_log_likelihood
                        || *holdout_rescaled_samples < 2
                        || !holdout_rescaled_mean.is_finite()
                        || !holdout_rescaled_standard_error.is_finite()
                        || *holdout_rescaled_standard_error <= 0.0
                        || (holdout_rescaled_mean - 1.0).abs()
                            > 2.0 * holdout_rescaled_standard_error
                    {
                        return Err("invalid warmup public candidate evidence".into());
                    }
                }
                if let CandidateEvidence::Online {
                    seed_parameters_sha256,
                    seed_parameters,
                    seed_cut,
                    seed_position: _,
                    updates,
                    exposure_seconds,
                } = &scored.candidate.evidence
                {
                    seed_parameters.validate(0.0, 10000)?;
                    if *seed_parameters_sha256
                        != mm_core::joint::controller::fingerprint(seed_parameters)?
                        || seed_parameters.beta != scored.candidate.parameters.beta
                        || seed_parameters.channels.len()
                            != scored.candidate.parameters.channels.len()
                        || seed_parameters
                            .channels
                            .iter()
                            .zip(&scored.candidate.parameters.channels)
                            .any(|(seed, candidate)| {
                                seed.kind != candidate.kind
                                    || (!is_poisson_reference && seed.cap != candidate.cap)
                                    || seed.mark_scale != candidate.mark_scale
                                    || !seed.marks.same_support(&candidate.marks)
                                    || seed.weights.len() != candidate.weights.len()
                            })
                        || mm_core::journal::parse_hex(&seed_cut.chain_hash).is_none()
                        || seed_cut.sequence >= scored.candidate.trained_through.sequence
                        || *updates == 0
                        || !exposure_seconds.is_finite()
                        || *exposure_seconds <= 0.0
                    {
                        return Err("invalid online public candidate training evidence".into());
                    }
                }
                if let Some(evidence) = &scored.candidate.prospective {
                    if mm_core::journal::parse_hex(&evidence.scored_through.chain_hash).is_none() {
                        return Err("invalid prospective evidence WAL hash".into());
                    }
                    evidence.reference_parameters.validate(0.0, 10000)?;
                    evidence.poisson_parameters.validate(0.0, 10000)?;
                    if evidence.reference_parameters_sha256
                        != mm_core::joint::controller::fingerprint(&evidence.reference_parameters)?
                        || evidence.poisson_parameters_sha256
                            != mm_core::joint::controller::fingerprint(
                                &evidence.poisson_parameters,
                            )?
                        || !evidence.poisson_training_exposure.is_finite()
                        || evidence.poisson_training_exposure <= 0.0
                        || !matches!(&scored.candidate.evidence, CandidateEvidence::Online { exposure_seconds, .. } if *exposure_seconds == evidence.poisson_training_exposure)
                        || evidence.poisson_training_events.len()
                            != scored.candidate.parameters.channels.len()
                        || evidence.poisson_training_events.contains(&0)
                        || evidence.poisson_parameters.beta != scored.candidate.parameters.beta
                        || evidence.poisson_parameters.channels.len()
                            != scored.candidate.parameters.channels.len()
                        || evidence
                            .poisson_parameters
                            .channels
                            .iter()
                            .zip(&scored.candidate.parameters.channels)
                            .zip(&evidence.poisson_training_events)
                            .any(|((poisson, candidate), events)| {
                                poisson.kind != candidate.kind
                                    || poisson.mark_scale != candidate.mark_scale
                                    || poisson.marks != candidate.marks
                                    || poisson.weights.len() != candidate.weights.len()
                                    || poisson.cap
                                        != 2.0
                                            * (*events as f64 / evidence.poisson_training_exposure)
                            })
                        || evidence
                            .poisson_parameters
                            .excitation
                            .iter()
                            .flatten()
                            .flatten()
                            .any(|a| *a != 0.0)
                        || evidence
                            .poisson_parameters
                            .channels
                            .iter()
                            .any(|channel| channel.weights.iter().any(|weight| *weight != 0.0))
                        || evidence.scored_through.sequence > *sequence
                        || (evidence.scored_through.sequence == *sequence
                            && evidence.scored_through.chain_hash
                                != mm_core::journal::hex(position_hash))
                        || evidence.scored_through.sequence
                            <= scored.candidate.trained_through.sequence
                        || evidence.last_observation_sequence > evidence.scored_through.sequence
                        || evidence.last_observation_sequence
                            <= scored.candidate.trained_through.sequence
                        || evidence.reference_parameters_sha256.len() != 64
                        || !evidence
                            .reference_parameters_sha256
                            .bytes()
                            .all(|byte| byte.is_ascii_hexdigit())
                        || !evidence.scoring_origin_time.is_finite()
                        || evidence.records == 0
                        || evidence.events == 0
                        || !evidence.exposure_seconds.is_finite()
                        || evidence.exposure_seconds <= 0.0
                        || evidence.rescaled_samples > evidence.events
                        || evidence.rescaled_mean.is_none_or(|(mean, error)| {
                            evidence.rescaled_samples < 2
                                || !mean.is_finite()
                                || mean < 0.0
                                || !error.is_finite()
                                || error <= 0.0
                                || (mean - 1.0).abs() > 2.0 * error
                        })
                        || !evidence.candidate_log_likelihood.is_finite()
                        || !evidence.reference_log_likelihood.is_finite()
                        || evidence.poisson_parameters_sha256.len() != 64
                        || !evidence
                            .poisson_parameters_sha256
                            .bytes()
                            .all(|byte| byte.is_ascii_hexdigit())
                        || !evidence.poisson_log_likelihood.is_finite()
                        || evidence.candidate_log_likelihood <= evidence.poisson_log_likelihood
                        || evidence.candidate_log_likelihood <= evidence.reference_log_likelihood
                    {
                        return Err("invalid prospective public candidate evidence".into());
                    }
                }
                scored.filter.validate_checkpoint(
                    &scored.candidate.parameters,
                    ONLINE_CLOCK,
                    *sequence,
                )?;
            }
            if let Some(challenge) = &current.challenger {
                let incumbent = current
                    .incumbent
                    .as_ref()
                    .ok_or("public challenger lacks an incumbent")?;
                let candidate = &challenge.scored.candidate;
                let poisson = &challenge.poisson_reference.candidate;
                if challenge.collected_start > current.collected
                    || !challenge.scoring_origin_time.is_finite()
                    || challenge.incumbent_reference.candidate.parameters_sha256
                        != incumbent.candidate.parameters_sha256
                    || poisson.trained_through.sequence != candidate.trained_through.sequence
                    || poisson.trained_through.chain_hash != candidate.trained_through.chain_hash
                    || mm_core::joint::controller::fingerprint(&poisson.evidence)?
                        != mm_core::joint::controller::fingerprint(&candidate.evidence)?
                    || poisson.prospective.is_some()
                    || !challenge.poisson_training_exposure.is_finite()
                    || challenge.poisson_training_exposure <= 0.0
                    || !matches!(&candidate.evidence, CandidateEvidence::Online { exposure_seconds, .. } if *exposure_seconds == challenge.poisson_training_exposure)
                    || challenge.poisson_training_events.len()
                        != candidate.parameters.channels.len()
                    || challenge.poisson_training_events.contains(&0)
                    || poisson.parameters.beta != candidate.parameters.beta
                    || poisson.parameters.channels.len() != candidate.parameters.channels.len()
                    || poisson
                        .parameters
                        .channels
                        .iter()
                        .zip(&candidate.parameters.channels)
                        .zip(&challenge.poisson_training_events)
                        .any(|((poisson, candidate), events)| {
                            poisson.kind != candidate.kind
                                || poisson.mark_scale != candidate.mark_scale
                                || poisson.marks != candidate.marks
                                || poisson.weights.len() != candidate.weights.len()
                                || poisson.cap
                                    != 2.0 * (*events as f64 / challenge.poisson_training_exposure)
                        })
                    || poisson
                        .parameters
                        .excitation
                        .iter()
                        .flatten()
                        .flatten()
                        .any(|a| *a != 0.0)
                    || poisson
                        .parameters
                        .channels
                        .iter()
                        .any(|channel| channel.weights.iter().any(|weight| *weight != 0.0))
                {
                    return Err("public challenger comparison identity or cut mismatch".into());
                }
            }
            if let Some((seed, learned)) = &current.trainer {
                learned.validate(0.0, 10000)?;
                let base = &seed.candidate.parameters;
                if seed.filter.stats.estimator.is_none()
                    || learned.beta != base.beta
                    || learned.channels.len() != base.channels.len()
                    || learned.channels.iter().zip(&base.channels).any(|(a, b)| {
                        a.kind != b.kind
                            || a.cap != b.cap
                            || a.mark_scale != b.mark_scale
                            || !a.marks.same_support(&b.marks)
                            || a.weights.len() != b.weights.len()
                    })
                {
                    return Err("public learner parameter structure mismatch".into());
                }
            } else if current.incumbent.is_some() {
                return Err("public learner checkpoint lacks incremental trainer".into());
            }
        } else if current.incumbent.is_some()
            || current.trainer.is_some()
            || current.challenger.is_some()
        {
            return Err("public learner checkpoint lacks WAL cut".into());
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
        self.requests_ready = self
            .position
            .as_ref()
            .map(|(_, _, state)| learner::replay_request_readiness(state));
        evidence_checkpoint::publish_state(directory, SNAPSHOT, checkpoint, self)?;
        self.publish_committed(directory, checkpoint, contract)?;
        // Keep the training cut and its successors available for a release
        // consumer to authenticate the candidate's evidence chain. Before
        // warmup there is no cut to anchor, so retain the journal from zero.
        let mut floor = self
            .incumbent
            .as_ref()
            .map_or(0, |scored| scored.candidate.trained_through.sequence);
        for scored in self
            .incumbent
            .iter()
            .chain(self.trainer.iter().map(|(scored, _)| scored))
            .chain(self.challenger.iter().flat_map(|challenge| {
                [
                    &challenge.scored,
                    &challenge.incumbent_reference,
                    &challenge.poisson_reference,
                ]
            }))
        {
            floor = floor.min(scored.candidate.trained_through.sequence);
            if let CandidateEvidence::Online { seed_cut, .. } = &scored.candidate.evidence {
                floor = floor.min(seed_cut.sequence);
            }
        }
        let bookmark = self
            .position
            .as_ref()
            .and_then(|(sequence, hash, _)| Some((*sequence, *hash, self.wal_position?)));
        learner::acknowledge(directory, contract, bookmark, Some(floor))
    }

    fn publish_committed(&self, directory: &Path, checkpoint: &str, contract: &str) -> Result<()> {
        let checkpoint_cut = self
            .position
            .as_ref()
            .map(|(sequence, hash, _)| CoreWatermark {
                sequence: *sequence,
                chain_hash: mm_core::journal::hex(hash),
            });
        publish_json(
            &directory.join(COMMITTED),
            &Committed {
                checkpoint_identity: checkpoint.into(),
                learner_contract: contract.into(),
                checkpoint_cut,
                incumbent: self.incumbent.as_ref().map(|scored| scored.candidate.clone()),
            },
        )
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
    training_position: ReadPosition,
    last_run_serial: Option<u64>,
) -> Result<Scored> {
    let window_records = runs.iter().map(|run| run.events.len() as u64).sum();
    let window_sha256 = crate::hash(
        &serde_json::to_vec(&(WINDOW_FORMAT, policy.time_origin_ns, &runs))
            .map_err(|e| e.to_string())?,
    );
    let fitted = crate::release_builder::fit_public_market(
        &runs,
        &policy.schema.trade_lots,
        policy.execution_latency_seconds,
        policy.holdout_fraction,
    )?;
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
    let calibration = fit
        .holdout_calibration
        .as_ref()
        .ok_or("public Hawkes fit has no held-out time-rescaling check")?;
    if window_records == 0
        || fit.train_events == 0
        || fit.holdout_events == 0
        || !fitted.split_time.is_finite()
        || !fitted.holdout_exposure_seconds.is_finite()
        || fitted.holdout_exposure_seconds <= 0.0
        || !fitted.time_resolution.is_finite()
        || fitted.time_resolution <= 0.0
        || calibration.count < 2
        || !calibration.mean.is_finite()
        || !calibration.standard_error.is_finite()
        || calibration.standard_error <= 0.0
        || (calibration.mean - 1.0).abs() > 2.0 * calibration.standard_error
    {
        return Err(format!(
            "public Hawkes fit fails held-out time-rescaling (mean {:e}, standard error {:e}, samples {})",
            calibration.mean, calibration.standard_error, calibration.count
        ));
    }
    let candidate = MarketCandidate {
        version: CANDIDATE_VERSION,
        instrument: instrument.into(),
        learner_contract: contract.into(),
        time_origin_ns: policy.time_origin_ns,
        parameters_sha256: mm_core::joint::controller::fingerprint(&parameters)?,
        parameters,
        trained_through: cut,
        training_position,
        prospective: None,
        evidence: CandidateEvidence::Warmup {
            window_sha256,
            window_records,
            plan_sha256: fitted.plan_sha256,
            split_time: fitted.split_time,
            holdout_exposure_seconds: fitted.holdout_exposure_seconds,
            time_resolution: fitted.time_resolution,
            train_events: fit.train_events,
            holdout_events: fit.holdout_events,
            holdout_log_likelihood: held_out,
            holdout_poisson_log_likelihood: poisson,
            holdout_rescaled_mean: calibration.mean,
            holdout_rescaled_standard_error: calibration.standard_error,
            holdout_rescaled_samples: calibration.count,
            note: fit.note,
        },
    };
    // Form the sufficient state of the last uninterrupted observed run as
    // part of warmup. This uses the frozen fit input and never applies its
    // records to the Trader or its journal.
    let mut memory: Option<mm_core::joint::hawkes::Memory> = None;
    let mut imbalance = None;
    let mut last_sampled_trade_ns = None;
    if last_run_serial.is_some() {
        let run = runs.last().ok_or("warmup run is missing")?;
        imbalance = run.start_imbalance;
        last_sampled_trade_ns = run.start_sampled_trade_ns;
        for event in &run.events {
            let time = event.end;
            if memory.as_ref().is_some_and(|state| time < state.time) {
                memory = None;
                imbalance = None;
                last_sampled_trade_ns = None;
            }
            if memory.is_none() {
                memory = Some(mm_core::joint::hawkes::Memory::empty(
                    &candidate.parameters,
                    time,
                )?);
            }
            let state = memory.as_mut().ok_or("warmup memory is missing")?;
            state.advance(&candidate.parameters, time)?;
            if let Some(trade) = event.trade {
                last_sampled_trade_ns = last_sampled_trade_ns.max(event.sampled_receive_ns);
                let kind = trade.hawkes_kind()?;
                let channel = candidate
                    .parameters
                    .channels
                    .iter()
                    .position(|channel| channel.kind == kind)
                    .ok_or("warmup Hawkes trade channel is missing")?;
                state.excite(
                    &candidate.parameters,
                    channel,
                    &mm_core::joint::hawkes::Mark {
                        quantity: trade.lots,
                        offset: 0,
                    },
                )?;
            }
            if let Some(value) = event.imbalance {
                imbalance = Some(value);
            }
        }
    }
    let filter = match (memory, imbalance) {
        (Some(memory), Some(imbalance)) => OnlineFilter::from_observed_state(
            &candidate.parameters,
            ONLINE_CLOCK,
            memory,
            &[imbalance],
            0,
        )?,
        _ => OnlineFilter::new(&candidate.parameters, ONLINE_CLOCK)?,
    };
    Ok(Scored {
        candidate,
        filter,
        ordinal: last_run_serial,
        last_sampled_trade_ns,
        failure: None,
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
    let (mut current, recovery) = PublicState::restore(
        directory,
        &checkpoint,
        &contract,
        &instrument,
        policy.time_origin_ns,
    )?;
    if let Some((sequence, hash, _)) = &current.position {
        let checkpoint_cut = CoreWatermark {
            sequence: *sequence,
            chain_hash: mm_core::journal::hex(hash),
        };
        if let Some(incumbent) = &current.incumbent
            && matches!(
                incumbent.candidate.evidence,
                CandidateEvidence::Online { .. }
            )
            && incumbent.candidate.prospective.is_none()
        {
            return Err("online incumbent lacks prospective scoring evidence".into());
        }
        // All live learning branches can affect the next promotion. Authenticate
        // their cuts before resuming any of them from the restored checkpoint.
        let candidates: Vec<_> = current
            .incumbent
            .iter()
            .chain(current.trainer.iter().map(|(scored, _)| scored))
            .chain(current.challenger.iter().flat_map(|challenge| {
                [
                    &challenge.scored,
                    &challenge.incumbent_reference,
                    &challenge.poisson_reference,
                ]
            }))
            .map(|scored| &scored.candidate)
            .collect();
        if let Some(verified) = verify_candidate_lineage(
            &config.core_wal, config.maximum_record_bytes, &candidates, &checkpoint_cut, None, None,
        )? {
            if current.wal_position.is_some_and(|saved| !saved.same_cut(verified.checkpoint)) {
                return Err("public checkpoint WAL bookmark does not match the retained frame".into());
            }
            current.wal_position = Some(verified.checkpoint);
        }
    }
    // Repair a missing or stale publication after a crash between the durable
    // checkpoint and its publication, including an empty restored state.
    current.publish_committed(directory, &checkpoint, &contract)?;
    let mut running: Option<std::thread::JoinHandle<Result<Scored>>> = None;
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
                Ok(scored) => {
                    publish_json(
                        &candidate_path(directory, &scored.candidate),
                        &scored.candidate,
                    )?;
                    let mut trainer = Scored::prospective(scored.candidate.clone(), &scored)?;
                    trainer.filter.enable_learning(&scored.candidate.parameters);
                    current.trainer = Some((trainer, scored.candidate.parameters.clone()));
                    current.last_decision = Some(format!(
                        "adopted warmup law {} at record {}",
                        scored.candidate.parameters_sha256,
                        scored.candidate.trained_through.sequence
                    ));
                    current.incumbent = Some(scored);
                    current.promotions += 1;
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
        // Leave the read position at the warmup cut until its law is ready.
        // Records committed during the build then enter the incremental trainer.
        if running.is_none()
            && let Some(cut) = PendingIndex::published_cut(&index)?
        {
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
                let poisson = &challenge.poisson_reference;
                let poisson_gain = poisson.log_likelihood();
                let scored_events: u64 = challenge
                    .scored
                    .filter
                    .stats
                    .channels
                    .iter()
                    .map(|c| c.events)
                    .sum();
                let candidate_stats = &challenge.scored.filter.stats;
                let comparable = |other: &Scored| {
                    let stats = &other.filter.stats;
                    other.failure.is_none()
                        && stats.unsupported_events == 0
                        && stats.watermark == candidate_stats.watermark
                        && stats.exposure_seconds == candidate_stats.exposure_seconds
                        && stats.channels.len() == candidate_stats.channels.len()
                        && stats.channels.iter().zip(&candidate_stats.channels)
                            .all(|(left, right)| left.events == right.events)
                        && stats.covered_intervals == candidate_stats.covered_intervals
                        && stats.reordered == candidate_stats.reordered
                        && stats.rescaling.samples == candidate_stats.rescaling.samples
                };
                let rescaling = candidate_stats.rescaling.mean_and_standard_error();
                let calibrated = rescaling
                    .is_some_and(|(mean, error)| error > 0.0 && (mean - 1.0).abs() <= 2.0 * error);
                let usable = challenge.scored.failure.is_none()
                    && comparable(reference)
                    && comparable(poisson)
                    && calibrated
                    && candidate_stats.exposure_seconds > 0.0
                    && candidate_stats.unsupported_events == 0
                    && scored_events > 0
                    && [poisson_gain, incumbent_gain, challenger_gain].into_iter().all(f64::is_finite);
                let verdict = format!(
                    "challenger {} against candidate {} on {} later scored events ({} unsupported): log-likelihood {challenger_gain:.3} against incumbent {incumbent_gain:.3} and Poisson {poisson_gain:.3}, time-rescaling {rescaling:?}",
                    challenge.scored.candidate.parameters_sha256,
                    current
                        .incumbent
                        .as_ref()
                        .map_or("none", |s| s.candidate.parameters_sha256.as_str()),
                    scored_events,
                    challenge.scored.filter.stats.unsupported_events,
                );
                if usable && challenger_gain > incumbent_gain && challenger_gain > poisson_gain {
                    let (sequence, hash, _) = current
                        .position
                        .as_ref()
                        .ok_or("scored candidate has no WAL cut")?;
                    let mut scored = challenge.scored;
                    scored.candidate.prospective = Some(ProspectiveEvidence {
                        reference_parameters_sha256: reference.candidate.parameters_sha256.clone(),
                        reference_parameters: reference.candidate.parameters.clone(),
                        scored_through: CoreWatermark {
                            sequence: *sequence,
                            chain_hash: mm_core::journal::hex(hash),
                        },
                        last_observation_sequence: scored.filter.stats.watermark,
                        scoring_origin_time: challenge.scoring_origin_time,
                        records: current.collected - challenge.collected_start,
                        events: scored_events,
                        exposure_seconds: scored.filter.stats.exposure_seconds,
                        rescaled_mean: rescaling,
                        rescaled_samples: scored.filter.stats.rescaling.samples,
                        candidate_log_likelihood: challenger_gain,
                        reference_log_likelihood: incumbent_gain,
                        poisson_parameters_sha256: poisson.candidate.parameters_sha256.clone(),
                        poisson_parameters: poisson.candidate.parameters.clone(),
                        poisson_training_events: challenge.poisson_training_events,
                        poisson_training_exposure: challenge.poisson_training_exposure,
                        poisson_log_likelihood: poisson_gain,
                    });
                    // advance authenticated the scoring suffix before applying
                    // it. Restored branches were verified before consuming new facts.
                    publish_json(
                        &candidate_path(directory, &scored.candidate),
                        &scored.candidate,
                    )?;
                    current.incumbent = Some(scored);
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
        if current.incumbent.is_none()
            && running.is_none()
            && current.challenger.is_none()
            && current.collected >= current.fitted_at.saturating_add(policy.minimum_records)
            && buys >= 2
            && sells >= 2
            && buys + sells >= 8
            && let Some((sequence, hash)) = current.position.as_ref().map(|p| (p.0, p.1))
        {
            let training_position = current.wal_position
                .ok_or("public warmup cut has no WAL bookmark")?;
            let runs = current.window();
            let last_run_serial = current
                .runs
                .back()
                .filter(|run| !run.events.is_empty())
                .map(|run| run.serial);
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
                        fit(&policy, &contract, &instrument, runs, cut, training_position, last_run_serial)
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
        if current.challenger.is_none()
            && current.collected >= current.fitted_at.saturating_add(policy.minimum_records)
            && let (Some(incumbent), Some((seed, learned)), Some((sequence, hash, _))) =
                (&current.incumbent, &current.trainer, &current.position)
            && let Some(scoring_origin_time) = seed.filter.stats.time
            && let Some(estimator) = &seed.filter.stats.estimator
            && let Some((poisson_training_events, poisson_training_exposure)) =
                seed.filter.completed_learning_sample()
        {
            let identity = mm_core::joint::controller::fingerprint(learned)?;
            if identity != incumbent.candidate.parameters_sha256 {
                let mut candidate = seed.candidate.clone();
                candidate.prospective = None;
                candidate.evidence = CandidateEvidence::Online {
                    seed_parameters_sha256: seed.candidate.parameters_sha256.clone(),
                    seed_parameters: seed.candidate.parameters.clone(),
                    seed_cut: seed.candidate.trained_through.clone(),
                    seed_position: seed.candidate.training_position,
                    updates: estimator.updates,
                    exposure_seconds: poisson_training_exposure,
                };
                candidate.parameters = learned.clone();
                candidate.parameters_sha256 = identity;
                candidate.trained_through = CoreWatermark {
                    sequence: *sequence,
                    chain_hash: mm_core::journal::hex(hash),
                };
                candidate.training_position = current.wal_position
                    .ok_or("public challenger cut has no WAL bookmark")?;
                publish_json(&candidate_path(directory, &candidate), &candidate)?;
                // Freeze the training-count Poisson baseline before any scoring record.
                let mut poisson = candidate.clone();
                for row in &mut poisson.parameters.excitation {
                    for coefficients in row {
                        coefficients.fill(0.0);
                    }
                }
                for (channel, count) in poisson
                    .parameters
                    .channels
                    .iter_mut()
                    .zip(&poisson_training_events)
                {
                    let rate = *count as f64 / poisson_training_exposure;
                    channel.cap = 2.0 * rate;
                    channel.weights.fill(0.0);
                }
                poisson.parameters.validate(0.0, 10000)?;
                poisson.parameters_sha256 =
                    mm_core::joint::controller::fingerprint(&poisson.parameters)?;
                current.challenger = Some(Challenge {
                    poisson_training_events,
                    poisson_training_exposure,
                    poisson_reference: Scored::prospective(poisson, seed)?,
                    incumbent_reference: Scored::prospective(incumbent.candidate.clone(), seed)?,
                    collected_start: current.collected,
                    scoring_origin_time,
                    scored: Scored::prospective(candidate, seed)?,
                });
                decided = true;
            }
            current.fitted_at = current.collected;
            changed = true;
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
