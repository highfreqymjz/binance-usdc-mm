//! Public market learning from committed public observations.
//!
//! A bounded initial window supplies the warmup law. Subsequent observations
//! update its parameters incrementally. Frozen challengers and incumbents are
//! scored on the same later observations before promotion. The resulting
//! market candidate carries no own-order or economic qualification.
use super::*;
use crate::{
    daemon::ConfigFile,
    learning_window::{PublicEvent, PublicRun, Spec},
    model_lifecycle::learner,
};
use mm_core::{
    control::model::MarketSupport,
    joint::{
        controller::fingerprint,
        fitting,
        hawkes::{EventKind, Parameters, batch::CountCalibration},
        numeric::FitOptions,
        online::OnlineFilter,
        statistics::rescaled_mean_calibrated,
    },
    journal::ReadPosition,
};
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    time::{Duration, Instant},
};

pub(super) mod official_mark;

const SNAPSHOT: &str = "public-state-v8.json.gz";
const WINDOW_FORMAT: &str = "public-runs-v4";
const BATCH_OBSERVATION: &str = "covered-marked-counts-reference-market-v4";
const STATUS: &str = "public-learner.json";
const COMMITTED: &str = "public-committed.json";
const STATUS_INTERVAL: Duration = Duration::from_secs(5);
const CANDIDATE_VERSION: u32 = 18;
const ONLINE_CLOCK: &str = "local-monotonic-receive-time";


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
    pub support: MarketSupport,
    pub maximum_market_age_ns: u64,
    /// Accepted records the rolling window holds; the oldest leave as new
    /// ones arrive. A resource bound, not a claim that so many are needed.
    pub window_receipts: usize,
    /// Accepted records before fitting or refitting. A cadence bound, not a
    /// claim that so many records suffice for qualification.
    pub minimum_records: u64,
    /// Measured execution timescale, when available. Public-only fits use the
    /// observed receipt clock resolution as the decay floor.
    #[serde(default)]
    pub execution_latency_seconds: Option<f64>,
    pub holdout_fraction: f64,
    /// Confidence used by stationary-memory bounds and candidate promotion.
    pub statistical_confidence: f64,
}
impl PublicLearning {
    pub fn validate(&self) -> Result<()> {
        if !self.directory.is_absolute()
            || self.imbalance_levels == 0
            || self.window_receipts == 0
            || self.minimum_records == 0
            || self.maximum_market_age_ns == 0
            || self.execution_latency_seconds.is_some_and(|latency| !latency.is_finite() || latency <= 0.0)
            || !(self.holdout_fraction > 0.0 && self.holdout_fraction < 1.0)
            || !(self.statistical_confidence.is_finite()
                && self.statistical_confidence > 0.0
                && self.statistical_confidence < 1.0)
        {
            return Err(
                "invalid public learning policy: an absolute directory, positive levels, window, \
                 record and age bounds, a positive latency and a holdout fraction in (0, 1)"
                    .into(),
            );
        }
        self.spec().map(|_| ())
    }

    fn spec(&self) -> Result<crate::learning_window::Spec> {
        let spec = Spec {
            time_origin_ns: self.time_origin_ns,
            imbalance_levels: self.imbalance_levels,
            support: self.support.clone(),
            maximum_market_age_ns: self.maximum_market_age_ns,
            schema: self.schema.clone(),
        };
        spec.validate()?;
        Ok(spec)
    }
}

/// Identity of a learner's contract with its Trader: its checkpoints and its
/// WAL retention acknowledgement belong to exactly this policy and binding.
pub(crate) fn identity(policy: &PublicLearning, binding: &Binding) -> Result<String> {
    mm_core::joint::controller::fingerprint(&("public-market-learner-v4", policy, binding))
}

fn checkpoint_identity(policy: &PublicLearning, binding: &Binding) -> Result<String> {
    mm_core::joint::controller::fingerprint(&(
        "public-market-checkpoint-v19",
        binding,
        policy.time_origin_ns,
        &policy.schema,
        policy.imbalance_levels,
        &policy.support,
        policy.maximum_market_age_ns,
        policy.window_receipts,
        policy.minimum_records,
        policy.execution_latency_seconds,
        policy.holdout_fraction,
        policy.statistical_confidence,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count_calibration: Option<CountCalibration>,
    pub candidate_log_likelihood: f64,
    pub reference_log_likelihood: f64,
    /// Anytime-valid log-evidence threshold for promotion. The comparison
    /// spends the declared error probability over all candidate attempts and
    /// corrects for the full/ablated and incumbent/Poisson comparisons.
    pub promotion_log_evidence_threshold: f64,
    pub with_reference_market_log_likelihood: f64,
    pub without_reference_market_log_likelihood: f64,
    pub poisson_parameters_sha256: String,
    /// Frozen training-count baseline scored on the same observations.
    pub poisson_parameters: Parameters,
    /// Counts and exposure used to fit the frozen Poisson baseline.
    pub poisson_training_events: Vec<u64>,
    pub poisson_training_exposure: f64,
    pub poisson_log_likelihood: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "method")]
pub enum CandidateEvidence {
    Warmup(WarmupEvidence),
    Online(OnlineEvidence),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WarmupEvidence {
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    holdout_rescaled_mean: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    holdout_rescaled_standard_error: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    holdout_rescaled_samples: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    holdout_count_calibration: Option<CountCalibration>,
    note: String,
}

fn sequential_log_evidence_threshold(
    confidence: f64,
    attempt: u64,
    comparisons: f64,
) -> Result<f64> {
    if !confidence.is_finite()
        || !(0.0..1.0).contains(&confidence)
        || attempt == 0
        || !comparisons.is_finite()
        || comparisons < 1.0
    {
        return Err("invalid sequential evidence threshold inputs".into());
    }
    let attempt = attempt as f64;
    let alpha = 1.0 - confidence;
    // The attempt allocations telescope to alpha. Ville's inequality makes
    // each frozen point-process likelihood ratio valid at any scoring time,
    // and this threshold applies the union bound across the score comparisons.
    let allocated_alpha = alpha / (attempt * (attempt + 1.0));
    let threshold = (comparisons / allocated_alpha).ln();
    if !threshold.is_finite() || threshold <= 0.0 {
        return Err("sequential evidence threshold overflow".into());
    }
    Ok(threshold)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnlineEvidence {
    seed_parameters_sha256: String,
    /// Frozen law from which the incremental estimator started.
    seed_parameters: Parameters,
    seed_cut: CoreWatermark,
    seed_position: ReadPosition,
    updates: u64,
    exposure_seconds: f64,
}

impl<'de> Deserialize<'de> for CandidateEvidence {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        use serde::de::Error;
        // Internally tagged deserialization buffers arbitrary-precision JSON
        // numbers as maps. Dispatch the tag before decoding the typed fields.
        let mut fields = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        let method = fields.remove("method").ok_or_else(|| D::Error::missing_field("method"))?;
        let payload = serde_json::Value::Object(fields);
        match method.as_str() {
            Some("Warmup") => serde_json::from_value(payload).map(Self::Warmup),
            Some("Online") => serde_json::from_value(payload).map(Self::Online),
            _ => return Err(D::Error::custom("invalid public candidate evidence method")),
        }.map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod evidence_tests {
    use super::CandidateEvidence;

    #[test]
    fn reads_fractional_fields_from_tagged_checkpoint() -> serde_json::Result<()> {
        let input = r#"{"method":"Warmup","window_sha256":"window","window_records":42,"plan_sha256":"plan","split_time":204.97412345678934,"holdout_exposure_seconds":11.125,"time_resolution":1e-9,"train_events":35,"holdout_events":7,"holdout_log_likelihood":-72.3,"holdout_poisson_log_likelihood":-80.125,"note":"fixture"}"#;
        let evidence: CandidateEvidence = serde_json::from_reader(input.as_bytes())?;
        let CandidateEvidence::Warmup(payload) = &evidence else {
            panic!("expected warmup evidence");
        };
        assert_eq!(payload.split_time, 204.97412345678934);
        assert_eq!(payload.time_resolution, 1e-9);
        let encoded = serde_json::to_vec(&evidence)?;
        let wire: serde_json::Value = serde_json::from_slice(&encoded)?;
        assert_eq!(wire["method"], "Warmup");
        let CandidateEvidence::Warmup(restored) = serde_json::from_slice(&encoded)? else {
            panic!("expected round-tripped warmup evidence");
        };
        assert_eq!(restored.split_time.to_bits(), payload.split_time.to_bits());
        Ok(())
    }
}

/// A candidate and its prospective score: the online likelihood of every
/// record accepted since it was fitted.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scored<C = MarketCandidate> {
    candidate: C,
    score: ProspectiveScore,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProspectiveScore {
    filter: OnlineFilter,
    ordinal: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_sampled_trade_ns: Option<u64>,
    failure: Option<String>,
}

impl ProspectiveScore {
    fn from_seed(filter: OnlineFilter, seed: &Self) -> Self {
        Self {
            filter,
            ordinal: seed.ordinal,
            last_sampled_trade_ns: seed.last_sampled_trade_ns,
            failure: None,
        }
    }

    fn interrupt(&mut self, learned: Option<&mut Parameters>) {
        if self.failure.is_some() {
            return;
        }
        if let Some(parameters) = learned
            && let Err(reason) = self.filter.finish_learning_interval(parameters)
        {
            self.failure = Some(reason);
            return;
        }
        self.filter.interrupt();
        self.ordinal = None;
        self.last_sampled_trade_ns = None;
    }

    fn observe(
        &mut self,
        law: &Parameters,
        record: &PublicEvent,
        ordinal: u64,
        watermark: u64,
        mut learned: Option<&mut Parameters>,
    ) {
        if self.failure.is_some() {
            return;
        }
        if self.ordinal != Some(ordinal) {
            self.interrupt(learned.as_deref_mut());
            if self.failure.is_some() {
                return;
            }
            self.ordinal = Some(ordinal);
        }
        let time = record.end;
        let event = if let Some(trade) = record.trade {
            if !record.batch_trade_time(&mut self.last_sampled_trade_ns) {
                if let Some(parameters) = learned.as_deref_mut()
                    && let Err(reason) = self.filter.finish_learning_interval(parameters)
                {
                    self.failure = Some(reason);
                    return;
                }
                self.filter.interrupt();
                self.filter.stats.watermark = self.filter.stats.watermark.max(watermark);
                return;
            }
            let kind = match trade.hawkes_kind() {
                Ok(kind) => kind,
                Err(reason) => {
                    self.failure = Some(reason);
                    return;
                }
            };
            let Some(channel) = law.channels.iter().position(|c| c.kind == kind) else {
                self.failure = Some(format!(
                    "online Hawkes law lacks observed trade channel {kind:?}"
                ));
                return;
            };
            Some((channel, trade.lots))
        } else {
            None
        };
        let events = event.as_slice();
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
            Some(&record.covariates),
            watermark,
        ) {
            self.failure = Some(reason);
        }
    }

    fn log_likelihood(&self) -> f64 {
        self.filter.stats.log_likelihood()
    }
}

/// The Poisson comparison keeps only its frozen law alongside the score.
#[derive(Serialize, Deserialize)]
struct PoissonReference {
    parameters: Parameters,
}

/// A fit waiting for the events that decide between it and the incumbent.
#[derive(Serialize, Deserialize)]
struct Challenge {
    scored: Scored,
    incumbent_reference: ProspectiveScore,
    without_reference_market: Scored<PoissonReference>,
    poisson_reference: Scored<PoissonReference>,
    collected_start: u64,
    scoring_origin_time: f64,
    /// Training counts used to freeze the independent Poisson comparison.
    poisson_training_events: Vec<u64>,
}

fn without_reference_market(mut parameters: Parameters) -> Parameters {
    for channel in &mut parameters.channels {
        if let Some(weight) = channel.weights.get_mut(2) {
            *weight = 0.0;
        }
    }
    parameters
}

fn poisson_reference_parameters(
    mut poisson: Parameters,
    events: &[u64],
    exposure: f64,
) -> Result<Parameters> {
    if !exposure.is_finite()
        || exposure <= 0.0
        || events.len() != poisson.channels.len()
        || events.contains(&0)
    {
        return Err("invalid Poisson training counts or exposure".into());
    }
    for coefficients in poisson.excitation.iter_mut().flatten() {
        coefficients.fill(0.0);
    }
    for (channel, count) in poisson.channels.iter_mut().zip(events) {
        channel.cap = 2.0 * (*count as f64 / exposure);
        channel.weights.fill(0.0);
    }
    Ok(poisson)
}

/// Published law and qualification.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Incumbent {
    candidate: MarketCandidate,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicState {
    /// Incremental Mark information has its own atomic checkpoint. Its commit
    /// precedes this state and the shared WAL retention acknowledgement.
    #[serde(skip)]
    official_mark: official_mark::Learning,
    position: Option<(u64, [u8; 32], Arc<State>)>,
    /// The request budget's readiness of the state at `position`. A state
    /// does not read it back from its own encoding (as a Core checkpoint
    /// carries it in its header), and a replay continued from a state
    /// without it refuses the next exclusive-window record.
    #[serde(deserialize_with = "Option::deserialize")]
    requests_ready: Option<[bool; 2]>,
    #[serde(deserialize_with = "Option::deserialize")]
    wal_position: Option<mm_core::journal::ReadPosition>,
    /// Binds the candidates verified at this checkpoint to its physical cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    candidate_lineage_sha256: Option<String>,
    /// Receipt admission state and the current coverage boundary.
    gate: Option<Assembler>,
    /// The rolling warmup window, oldest first, until a qualified law exists.
    #[serde(default, skip_serializing_if = "std::collections::VecDeque::is_empty")]
    runs: std::collections::VecDeque<PublicRun>,
    /// Identifies coverage breaks to the online filters, including after warmup.
    run_serial: u64,
    #[serde(skip)]
    held: usize,
    #[serde(skip)]
    aggressors: [u64; 2],
    collected: u64,
    last_receive_ns: u64,
    /// `collected` when the last fit was started.
    fitted_at: u64,
    incumbent: Option<Incumbent>,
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
pub(super) struct Committed<C = MarketCandidate> {
    checkpoint_identity: String,
    learner_contract: String,
    checkpoint_cut: Option<CoreWatermark>,
    incumbent: Option<C>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    anchor: Option<PublicationAnchor>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicationAnchor {
    position: ReadPosition,
    sha256: String,
}

impl PublicationAnchor {
    fn digest(
        identity: &str,
        contract: &str,
        cut: &CoreWatermark,
        position: ReadPosition,
        candidate: &MarketCandidate,
    ) -> Result<String> {
        mm_core::joint::controller::fingerprint(&(
            "public-release-anchor-v1",
            identity,
            contract,
            cut,
            position,
            candidate,
        ))
    }
}

impl Committed {
    pub(super) fn read(
        config: &ConfigFile, policy: &PublicLearning, state: Option<&State>, committed: &CoreWatermark,
    ) -> Result<Self> {
        // Pin the release and its acknowledged bookmarks together while
        // opening the frames. The writer and reclaimer take this lock
        // exclusively when replacing the release or unlinking its WAL.
        let _retention = learner::try_read_retention(&policy.directory)?;
        let publication: Self = learner::read(&policy.directory.join(COMMITTED))?
            .ok_or("awaiting a committed public learner publication")?;
        let checkpoint = checkpoint_identity(policy, &config.binding)?;
        let contract = identity(policy, &config.binding)?;
        if publication.checkpoint_identity != checkpoint || publication.learner_contract != contract {
            return Err("public publication belongs to another checkpoint contract".into());
        }
        if let Some(candidate) = &publication.incumbent {
            let cut = publication.checkpoint_cut.as_ref().ok_or("public release cut missing")?;
            if cut.sequence > committed.sequence
                || (cut.sequence == committed.sequence && cut.chain_hash != committed.chain_hash)
            {
                return Err("public release is outside the Trader's committed WAL cut".into());
            }
            let anchor = publication.anchor.as_ref().ok_or("public release anchor missing")?;
            if anchor.sha256 != PublicationAnchor::digest(&checkpoint, &contract, cut, anchor.position, candidate)?
                || candidate.version != CANDIDATE_VERSION
                || candidate.learner_contract != contract
                || candidate.instrument != config.binding.contract.identity.instrument
                || candidate.time_origin_ns != policy.time_origin_ns
                || candidate.trained_through.sequence >= cut.sequence
                    && candidate.trained_through != *cut
                || candidate.prospective.as_ref().is_some_and(|proof| {
                    proof.scored_through.sequence <= candidate.trained_through.sequence
                        || proof.scored_through.sequence > cut.sequence
                        || (proof.scored_through.sequence == cut.sequence && proof.scored_through != *cut)
                })
            {
                return Err("public release disagrees with its checkpoint or candidate identity".into());
            }
            let hash = mm_core::journal::parse_hex(&cut.chain_hash).ok_or("invalid public release chain hash")?;
            mm_core::journal::Journal::reader_after_position(
                &config.core_wal, config.maximum_record_bytes, anchor.position, (cut.sequence, hash),
            )?;
            if !state.is_some_and(|state| candidate.cuts_received_by(state)) {
                let training_hash = mm_core::journal::parse_hex(&candidate.trained_through.chain_hash)
                    .ok_or("invalid public candidate training hash")?;
                mm_core::journal::Journal::reader_after_position(
                    &config.core_wal, config.maximum_record_bytes, candidate.training_position,
                    (candidate.trained_through.sequence, training_hash),
                )?;
            }
        } else if publication.anchor.is_some() {
            return Err("public release has an anchor without an incumbent".into());
        }
        Ok(publication)
    }

    pub(super) fn incumbent(&self) -> Option<&MarketCandidate> {
        self.incumbent.as_ref()
    }

}

impl MarketCandidate {
    fn cuts_received_by(&self, state: &State) -> bool {
        state.has_market_cut_receipt(
            (self.trained_through.sequence, &self.trained_through.chain_hash),
            self.prospective.as_ref().map(|proof| {
                (proof.scored_through.sequence, proof.scored_through.chain_hash.as_str())
            }),
        )
    }
}

#[derive(Serialize)]
struct Status<'a> {
    official_mark: official_mark::Status<'a>,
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
    trainer_online: Option<&'a mm_core::joint::online::OnlineStats>,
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
    fn interrupt_scores(&mut self) -> Result<()> {
        if let Some((trainer, learned)) = &mut self.trainer {
            trainer.score.interrupt(Some(learned));
            if let Some(reason) = &trainer.score.failure {
                return Err(reason.clone());
            }
        }
        if let Some(challenge) = &mut self.challenger {
            challenge.scored.score.interrupt(None);
            challenge.incumbent_reference.interrupt(None);
            challenge.without_reference_market.score.interrupt(None);
            challenge.poisson_reference.score.interrupt(None);
        }
        Ok(())
    }

    fn checkpoint_candidates(
        &self,
    ) -> impl Iterator<Item = (&MarketCandidate, Option<&OnlineFilter>)> {
        self.incumbent
            .iter()
            .map(|incumbent| (&incumbent.candidate, None))
            .chain(
                self.trainer
                    .iter()
                    .map(|(trainer, _)| (&trainer.candidate, Some(&trainer.score.filter))),
            )
            .chain(self.challenger.iter().map(|challenge| {
                (
                    &challenge.scored.candidate,
                    Some(&challenge.scored.score.filter),
                )
            }))
    }

    fn candidate_lineage_digest(&self) -> Result<Option<String>> {
        let candidates: Vec<_> = self
            .checkpoint_candidates()
            .map(|(candidate, _)| candidate)
            .collect();
        if candidates.is_empty() {
            return Ok(None);
        }
        let (sequence, hash, _) = self
            .position
            .as_ref()
            .ok_or("public candidate state has no WAL cut")?;
        let position = self
            .wal_position
            .ok_or("public candidate state has no WAL bookmark")?;
        mm_core::joint::controller::fingerprint(&(sequence, hash, position, candidates)).map(Some)
    }

    /// Takes one committed public batch through the gates, and what they
    /// accept into the window and the scores.
    fn consume(
        &mut self,
        policy: &PublicLearning,
        spec: &crate::learning_window::Spec,
        batch: &LearningReceipt<'_>,
        core_trade_clock_rejected: bool,
    ) -> Result<()> {
        let state = batch.applied_state;
        if self.gate.is_none() {
            self.gate = Some(Assembler::new(spec.clone())?);
        }
        let gate = self.gate.as_mut().ok_or("public gate was not opened")?;
        let receive_ns = batch.frame.receive_ns;
        if receive_ns < self.last_receive_ns {
            gate.end("receive_clock_regressed");
        }
        // The Core journal holds no original wire bytes: canonical identity.
        let warming_up = self.incumbent.is_none();
        let piece = gate.push_public(state, batch, core_trade_clock_rejected, !warming_up)?;
        let coverage_open = gate.has_open_run();
        if let Some(piece) = piece {
            if !piece.continues || self.run_serial == 0 {
                self.official_mark.interrupt(batch.record_sequence, "public conditioning run changed");
                self.run_serial += 1;
                if warming_up {
                    // A run that never held a record leaves nothing behind.
                    if self.runs.back().is_some_and(|run| run.events.is_empty()) {
                        self.runs.pop_back();
                    }
                    self.runs.push_back(PublicRun {
                        start: piece.start,
                        start_covariates: None,
                        start_sampled_trade_ns: None,
                        events: Default::default(),
                    });
                }
            }
            let event = piece.event;
            self.collected = self.collected.saturating_add(1);
            let ordinal = self.run_serial;
            if let Some((trainer, learned)) = &mut self.trainer {
                trainer.score.observe(
                    &trainer.candidate.parameters,
                    &event,
                    ordinal,
                    batch.record_sequence,
                    Some(learned),
                );
                if let Some(reason) = &trainer.score.failure {
                    return Err(reason.clone());
                }
            }
            if let Some(challenge) = self.challenger.as_mut() {
                let incumbent = self
                    .incumbent
                    .as_ref()
                    .ok_or("public challenger lacks an incumbent")?;
                challenge.scored.score.observe(
                    &challenge.scored.candidate.parameters,
                    &event,
                    ordinal,
                    batch.record_sequence,
                    None,
                );
                challenge.incumbent_reference.observe(
                    &incumbent.candidate.parameters,
                    &event,
                    ordinal,
                    batch.record_sequence,
                    None,
                );
                challenge.without_reference_market.score.observe(
                    &challenge.without_reference_market.candidate.parameters,
                    &event,
                    ordinal,
                    batch.record_sequence,
                    None,
                );
                challenge.poisson_reference.score.observe(
                    &challenge.poisson_reference.candidate.parameters,
                    &event,
                    ordinal,
                    batch.record_sequence,
                    None,
                );
            }
            if warming_up {
                let run = self
                    .runs
                    .back_mut()
                    .ok_or("public window has no open run")?;
                self.held += 1;
                for (count, observed) in self.aggressors.iter_mut().zip(event.aggressor_counts()) {
                    *count += observed;
                }
                Arc::make_mut(&mut run.events).push_back(event);
            }
        }
        if !coverage_open {
            self.interrupt_scores()?;
            self.official_mark.interrupt(batch.record_sequence, "public conditioning coverage closed");
        }
        if batch.frame.facts.iter().any(|fact| matches!(fact, mm_core::input::Fact::OfficialMark(_))) {
            let mark_coordinates = if coverage_open {
                official_mark::coordinates(state, receive_ns)
            } else {
                Err("Official-Mark public conditioning coverage is closed".into())
            };
            self.official_mark.consume(batch, mark_coordinates, policy)?;
        } else if coverage_open {
            self.official_mark.expire_preceding_receipt(
                batch.record_sequence, receive_ns, policy.maximum_market_age_ns,
            );
        }
        self.last_receive_ns = receive_ns;
        if !warming_up {
            return Ok(());
        }
        // The oldest records leave. What remains of their run begins where
        // the last one that left ended, as a sequence observed from there.
        while self.held > policy.window_receipts {
            let Some(oldest) = self.runs.front_mut() else {
                break;
            };
            match Arc::make_mut(&mut oldest.events).pop_front() {
                Some(event) => {
                    oldest.start = event.end;
                    if event.trade.is_some()
                        && !event.batch_trade_time(&mut oldest.start_sampled_trade_ns)
                    {
                        oldest.start_covariates = None;
                    } else {
                        oldest.start_covariates = Some(event.covariates);
                    }
                    self.held -= 1;
                    for (count, observed) in
                        self.aggressors.iter_mut().zip(event.aggressor_counts())
                    {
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
        Ok(())
    }
    /// Reads the committed journal from the last position through `cut`.
    fn advance(
        &mut self,
        config: &ConfigFile,
        policy: &PublicLearning,
        spec: &crate::learning_window::Spec,
        cut: &CoreWatermark,
    ) -> Result<()> {
        let hash = mm_core::journal::parse_hex(&cut.chain_hash)
            .ok_or("invalid public learner WAL hash")?;
        let position = self.position.take();
        let mut wal_position = self.wal_position.take();
        let mut failure = None;
        let state = {
            let mut visit = |sequence: u64,
                             _chain_hash: [u8; 32],
                             _,
                             before: &State,
                             event: &Event,
                             after: &State|
             -> Result<()> {
                let coverage_break = match event {
                    Event::Restart => Some("canonical_restart"),
                    Event::BookInvalid { .. } => Some("canonical_book_invalid"),
                    Event::ClockDiscontinuity { .. } => Some("canonical_clock_discontinuity"),
                    _ => None,
                };
                if let Some(reason) = coverage_break {
                    self.official_mark.interrupt(sequence, reason);
                    if let Some(gate) = &mut self.gate {
                        gate.end(reason);
                    }
                    if let Err(reason) = self.interrupt_scores() {
                        failure.get_or_insert(reason);
                    }
                    return Ok(());
                }
                if let Event::EvidenceApplied {
                    frame, applied_ns, ..
                } = event
                    && let Some(batch) =
                        LearningReceipt::from_history(before, frame, *applied_ns, after, sequence)?
                    && let Err(reason) = self.consume(
                        policy,
                        spec,
                        &batch,
                        !frame.batch_trade_time_qualified(before.last_public_trade.as_ref()),
                    )
                {
                    failure.get_or_insert(reason);
                }
                Ok(())
            };
            let observes = |event: &Event| match event {
                Event::Restart | Event::BookInvalid { .. } | Event::ClockDiscontinuity { .. } => true,
                Event::EvidenceApplied { frame, .. } => LearningReceipt::observes_history_frame(frame),
                _ => false,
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
                    &super::LEARNER_DECODED_EVENTS,
                    observes,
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
                    Some(&super::LEARNER_DECODED_EVENTS),
                    observes,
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
            .cloned()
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
        lot: i64,
    ) -> Result<(Self, Recovery)> {
        let saved = evidence_checkpoint::read_state::<Self>(directory, SNAPSHOT, checkpoint)?;
        let checkpoint_loaded = saved.is_some();
        let mut current = saved.unwrap_or_default();
        if let Some(gate) = &mut current.gate {
            gate.restore_public_gate()?;
        }
        if let Some((_, _, state)) = &mut current.position {
            let readiness = current.requests_ready.ok_or(
                "public learner checkpoint lacks the request budget readiness of its state",
            )?;
            learner::restore_replay_request_readiness(Arc::make_mut(state), readiness);
        }
        if current.incumbent.is_some() {
            current.runs = Default::default();
        }
        for run in &current.runs {
            if !run.start.is_finite()
                || run.start < 0.0
                || run.start_covariates.is_some_and(|values| values.iter().any(|value| !value.is_finite()))
                || run.start_sampled_trade_ns.is_some_and(|sample| {
                    mm_core::control::model::model_time(time_origin_ns, sample)
                        .is_ok_and(|time| time > run.start)
                })
            {
                return Err("invalid public checkpoint run boundary".into());
            }
            let mut previous = run.start;
            for event in run.events.iter() {
                let time =
                    mm_core::control::model::model_time(time_origin_ns, event.receive_ns)?;
                if time != event.end
                    || event.end < previous
                    || event.covariates.iter().any(|value| !value.is_finite())
                    || event
                        .sampled_receive_ns
                        .is_some_and(|sampled| sampled > event.receive_ns)
                    || (event.core_trade_clock_rejected && event.trade.is_none())
                    || event.trade.is_some_and(|trade| {
                        !matches!(trade.side, -1 | 1)
                            || trade.price_atoms <= 0
                            || trade.lots <= 0
                            || trade.normal_quantity_atoms.is_some_and(|quantity| {
                                trade
                                    .lots
                                    .checked_mul(lot)
                                    .is_none_or(|total| !(0..=total).contains(&quantity))
                            })
                    })
                {
                    return Err(
                        "public checkpoint window contains an invalid receipt or native mark"
                            .into(),
                    );
                }
                previous = event.end;
                current.held += 1;
                for (count, observed) in current.aggressors.iter_mut().zip(event.aggressor_counts())
                {
                    *count += observed;
                }
            }
        }
        if let Some((sequence, position_hash, _)) = &current.position {
            for (candidate, filter) in current.checkpoint_candidates() {
                candidate.parameters.validate(0.0, 10000)?;
                if candidate.parameters_sha256
                    != mm_core::joint::controller::fingerprint(&candidate.parameters)?
                    || candidate.trained_through.sequence > *sequence
                    || mm_core::journal::parse_hex(&candidate.trained_through.chain_hash).is_none()
                    || (candidate.trained_through.sequence == *sequence
                        && candidate.trained_through.chain_hash
                            != mm_core::journal::hex(position_hash))
                    || candidate.instrument != instrument
                    || candidate.learner_contract != contract
                    || candidate.time_origin_ns != time_origin_ns
                {
                    return Err("public learner candidate identity or cut mismatch".into());
                }
                if candidate.version != CANDIDATE_VERSION
                    || candidate.parameters.channels.iter().any(|channel| channel.weights.len() != 3)
                {
                    return Err("unsupported public candidate version".into());
                }
                if let CandidateEvidence::Warmup(WarmupEvidence {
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
                    holdout_count_calibration,
                    ..
                }) = &candidate.evidence
                {
                    let calibrated = match holdout_count_calibration {
                        Some(counts) => counts_match(counts, candidate.parameters.channels.len(), *holdout_events),
                        None => matches!(
                            (*holdout_rescaled_mean, *holdout_rescaled_standard_error, *holdout_rescaled_samples),
                            (Some(mean), Some(error), Some(count)) if count >= 2 && rescaled_mean_calibrated(mean, error)
                        ),
                    };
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
                        || !calibrated
                    {
                        return Err("invalid warmup public candidate evidence".into());
                    }
                }
                if let CandidateEvidence::Online(OnlineEvidence {
                    seed_parameters_sha256,
                    seed_parameters,
                    seed_cut,
                    seed_position: _,
                    updates,
                    exposure_seconds,
                }) = &candidate.evidence
                {
                    seed_parameters.validate(0.0, 10000)?;
                    if *seed_parameters_sha256
                        != mm_core::joint::controller::fingerprint(seed_parameters)?
                        || seed_parameters.beta != candidate.parameters.beta
                        || seed_parameters.channels.len() != candidate.parameters.channels.len()
                        || seed_parameters
                            .channels
                            .iter()
                            .zip(&candidate.parameters.channels)
                            .any(|(seed, candidate)| {
                                seed.kind != candidate.kind
                                    || seed.cap != candidate.cap
                                    || seed.mark_scale != candidate.mark_scale
                                    || !seed.marks.same_support(&candidate.marks)
                                    || seed.weights.len() != candidate.weights.len()
                            })
                        || mm_core::journal::parse_hex(&seed_cut.chain_hash).is_none()
                        || seed_cut.sequence >= candidate.trained_through.sequence
                        || *updates == 0
                        || !exposure_seconds.is_finite()
                        || *exposure_seconds <= 0.0
                    {
                        return Err("invalid online public candidate training evidence".into());
                    }
                }
                if let Some(evidence) = &candidate.prospective {
                    if mm_core::journal::parse_hex(&evidence.scored_through.chain_hash).is_none() {
                        return Err("invalid prospective evidence WAL hash".into());
                    }
                    evidence.reference_parameters.validate(0.0, 10000)?;
                    evidence.poisson_parameters.validate(0.0, 10000)?;
                    let expected_poisson = poisson_reference_parameters(
                        candidate.parameters.clone(),
                        &evidence.poisson_training_events,
                        evidence.poisson_training_exposure,
                    )?;
                    if evidence.reference_parameters_sha256
                        != mm_core::joint::controller::fingerprint(&evidence.reference_parameters)?
                        || evidence.poisson_parameters_sha256
                            != mm_core::joint::controller::fingerprint(
                                &evidence.poisson_parameters,
                            )?
                        || evidence.poisson_parameters_sha256
                            != mm_core::joint::controller::fingerprint(&expected_poisson)?
                        || !matches!(&candidate.evidence, CandidateEvidence::Online(OnlineEvidence { exposure_seconds, .. }) if *exposure_seconds == evidence.poisson_training_exposure)
                        || evidence.scored_through.sequence > *sequence
                        || (evidence.scored_through.sequence == *sequence
                            && evidence.scored_through.chain_hash
                                != mm_core::journal::hex(position_hash))
                        || evidence.scored_through.sequence <= candidate.trained_through.sequence
                        || evidence.last_observation_sequence > evidence.scored_through.sequence
                        || evidence.last_observation_sequence <= candidate.trained_through.sequence
                        || !evidence.scoring_origin_time.is_finite()
                        || evidence.records == 0
                        || evidence.events == 0
                        || !evidence.exposure_seconds.is_finite()
                        || evidence.exposure_seconds <= 0.0
                        || evidence.rescaled_samples > evidence.events
                        || !match &evidence.count_calibration {
                            Some(counts) => usize::try_from(evidence.events).is_ok_and(|events| {
                                counts_match(counts, candidate.parameters.channels.len(), events)
                            }),
                            None => evidence.rescaled_mean.is_some_and(|(mean, error)| {
                                evidence.rescaled_samples >= 2 && rescaled_mean_calibrated(mean, error)
                            }),
                        }
                        || !evidence.candidate_log_likelihood.is_finite()
                        || !evidence.reference_log_likelihood.is_finite()
                        || !evidence.promotion_log_evidence_threshold.is_finite()
                        || evidence.promotion_log_evidence_threshold <= 0.0
                        || !evidence.with_reference_market_log_likelihood.is_finite()
                        || evidence.candidate_log_likelihood != evidence.with_reference_market_log_likelihood.max(evidence.without_reference_market_log_likelihood)
                        || !evidence.without_reference_market_log_likelihood.is_finite()
                        || (candidate.parameters.channels.iter().any(|c| c.weights[2] != 0.0)
                            && evidence.candidate_log_likelihood <= evidence.without_reference_market_log_likelihood)
                        || evidence.candidate_log_likelihood < evidence.without_reference_market_log_likelihood
                        || [evidence.reference_log_likelihood, evidence.poisson_log_likelihood]
                            .into_iter()
                            .any(|baseline| {
                                let gain = evidence.candidate_log_likelihood - baseline;
                                !gain.is_finite() || gain < evidence.promotion_log_evidence_threshold
                            })
                    {
                        return Err("invalid prospective public candidate evidence".into());
                    }
                }
                if let Some(filter) = filter {
                    filter.validate_checkpoint(&candidate.parameters, ONLINE_CLOCK, *sequence)?;
                }
            }
            if let Some(challenge) = &current.challenger {
                let incumbent = current
                    .incumbent
                    .as_ref()
                    .ok_or("public challenger lacks an incumbent")?;
                let candidate = &challenge.scored.candidate;
                let CandidateEvidence::Online(OnlineEvidence {
                    exposure_seconds, ..
                }) = &candidate.evidence
                else {
                    return Err("public challenger lacks online training evidence".into());
                };
                let poisson = &challenge.poisson_reference.candidate;
                poisson.parameters.validate(0.0, 10000)?;
                let expected_poisson = poisson_reference_parameters(
                    candidate.parameters.clone(),
                    &challenge.poisson_training_events,
                    *exposure_seconds,
                )?;
                if challenge.collected_start > current.collected
                    || !challenge.scoring_origin_time.is_finite()
                    || mm_core::joint::controller::fingerprint(&poisson.parameters)?
                        != mm_core::joint::controller::fingerprint(&expected_poisson)?
                {
                    return Err("public challenger comparison identity or cut mismatch".into());
                }
                challenge.incumbent_reference.filter.validate_checkpoint(
                    &incumbent.candidate.parameters,
                    ONLINE_CLOCK,
                    *sequence,
                )?;
                let ablated = &challenge.without_reference_market;
                if fingerprint(&ablated.candidate.parameters)?
                    != fingerprint(&without_reference_market(candidate.parameters.clone()))?
                {
                    return Err("public challenger reference market ablation identity mismatch".into());
                }
                ablated.score.filter.validate_checkpoint(&ablated.candidate.parameters, ONLINE_CLOCK, *sequence)?;
                challenge
                    .poisson_reference
                    .score
                    .filter
                    .validate_checkpoint(&poisson.parameters, ONLINE_CLOCK, *sequence)?;
            }
            if let Some((seed, learned)) = &current.trainer {
                learned.validate(0.0, 10000)?;
                let base = &seed.candidate.parameters;
                if seed.score.filter.stats.estimator.is_none()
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
            || current.candidate_lineage_sha256.is_some()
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
        self.candidate_lineage_sha256 = self.candidate_lineage_digest()?;
        if let Some((sequence, hash, _)) = &self.position {
            let bookmark = self.wal_position.ok_or("Official-Mark checkpoint lacks its WAL bookmark")?;
            self.official_mark.save(directory, checkpoint, CoreWatermark {
                sequence: *sequence,
                chain_hash: mm_core::journal::hex(hash),
            }, bookmark)?;
        }
        evidence_checkpoint::publish_state(directory, SNAPSHOT, checkpoint, self)?;
        evidence_checkpoint::remove_stale_artifacts(
            directory,
            "public-state-v",
            ".json.gz",
            SNAPSHOT,
        )?;
        self.release_checkpoint(directory, checkpoint, contract)
    }

    fn release_checkpoint(&self, directory: &Path, checkpoint: &str, contract: &str) -> Result<()> {
        // Keep the incumbent's raw cuts until the verified installation is
        // covered by this learner's own durable checkpoint.
        let state = self.position.as_ref().map(|(_, _, state)| state.as_ref());
        let floor = self.incumbent.iter().map(|item| &item.candidate)
            .filter(|candidate| !state.is_some_and(|state| candidate.cuts_received_by(state)))
            .chain(self.challenger.iter().map(|item| &item.scored.candidate))
            .map(|candidate| candidate.trained_through.sequence)
            .min();
        let bookmark = self
            .position
            .as_ref()
            .and_then(|(sequence, hash, _)| Some((*sequence, *hash, self.wal_position?)));
        learner::acknowledge_after(directory, contract, bookmark, floor, || {
            self.publish_committed(directory, checkpoint, contract)
        })
    }

    fn publish_committed(&self, directory: &Path, checkpoint: &str, contract: &str) -> Result<()> {
        let checkpoint_cut = self
            .position
            .as_ref()
            .map(|(sequence, hash, _)| CoreWatermark {
                sequence: *sequence,
                chain_hash: mm_core::journal::hex(hash),
            });
        let incumbent = self
            .incumbent
            .as_ref()
            .map(|incumbent| &incumbent.candidate);
        let anchor = match (incumbent, &checkpoint_cut, self.wal_position) {
            (Some(candidate), Some(cut), Some(position)) => Some(PublicationAnchor {
                position,
                sha256: PublicationAnchor::digest(checkpoint, contract, cut, position, candidate)?,
            }),
            (Some(_), _, _) => return Err("public incumbent lacks its checkpoint bookmark".into()),
            (None, _, _) => None,
        };
        publish_json(
            &directory.join(COMMITTED),
            &Committed {
                checkpoint_identity: checkpoint.into(),
                learner_contract: contract.into(),
                checkpoint_cut,
                incumbent,
                anchor,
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
                official_mark: self.official_mark.status(),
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
                candidate: self
                    .incumbent
                    .as_ref()
                    .map(|incumbent| &incumbent.candidate),
                trainer_online: self
                    .trainer
                    .as_ref()
                    .map(|(trainer, _)| &trainer.score.filter.stats),
                challenger: self.challenger.as_ref().map(|c| &c.scored.candidate),
                challenger_online: self
                    .challenger
                    .as_ref()
                    .map(|c| &c.scored.score.filter.stats),
                economic_qualification: "none: public market dynamics only; no own fill, queue, exit or wealth is identified here",
            },
        )
    }
}

/// Fits the law of a frozen window. Runs on its own thread.
#[derive(Serialize)]
struct HawkesChannelPlan {
    kind: EventKind,
    aggressor_side: i8,
}

#[derive(Serialize)]
struct HawkesPlan {
    channels: [HawkesChannelPlan; 2],
    mark_edges: Vec<i64>,
    cap_multiple: f64,
    options: FitOptions,
    execution_latency_seconds: Option<f64>,
}

/// The Hawkes plan of the public aggressor stream: both aggressor channels,
/// the given trade-size bins and the deployment latency that bounds the
/// decay. The public Learner produces the committed market law used by the
/// release builder.
fn aggressor_hawkes_plan(trade_lots: &[i64], execution_latency_seconds: Option<f64>) -> Result<HawkesPlan> {
    if execution_latency_seconds.is_some_and(|latency| !latency.is_finite() || latency <= 0.0) {
        return Err("execution latency must be a positive measured duration (s)".into());
    }
    Ok(HawkesPlan {
        channels: [
            HawkesChannelPlan {
                kind: EventKind::ConsumeAsk,
                aggressor_side: 1,
            },
            HawkesChannelPlan {
                kind: EventKind::ConsumeBid,
                aggressor_side: -1,
            },
        ],
        mark_edges: trade_lots.to_vec(),
        cap_multiple: 10.0,
        options: FitOptions {
            iterations: 400,
            initial_step: 0.5,
            parameter_tolerance: 1e-6,
            objective_tolerance: 1e-9,
        },
        execution_latency_seconds,
    })
}
/// Fit marked counts on covered receive-time intervals.
struct PublicMarketFit {
    pub fit: fitting::HawkesFit,
    pub split_time: f64,
    pub holdout_exposure_seconds: f64,
    pub time_resolution: f64,
    pub plan_sha256: String,
    pub seed: Option<(mm_core::joint::hawkes::Memory, [f64; 2])>,
    pub last_sampled_trade_ns: Option<u64>,
}

fn fit_public_market(
    runs: &[crate::learning_window::PublicRun],
    last_run_open: bool,
    trade_lots: &[i64],
    execution_latency_seconds: Option<f64>,
    holdout_fraction: f64,
) -> Result<PublicMarketFit> {
    let plan = aggressor_hawkes_plan(trade_lots, execution_latency_seconds)?;
    let mut windows = Vec::new();
    let mut endpoints = Vec::new();
    let mut receipt_times = Vec::new();
    let mut receive_times = Vec::new();
    let mut open_window_index = None;
    let mut open_zero_duration = None;
    let mut last_sampled_trade_ns = None;

    for (index, run) in runs.iter().enumerate() {
        let mut previous_sample = run.start_sampled_trade_ns;
        let mut segment_endpoints = Vec::new();
        let mut segment = run
            .start_covariates
            .map(|covariates| public_segment(run.start, covariates));
        for event in run.events.iter() {
            if event.trade.is_some() && !event.batch_trade_time(&mut previous_sample) {
                if let Some(window) = segment.take().filter(|window| window.end > window.start) {
                    windows.push(window);
                    endpoints.push(std::mem::take(&mut segment_endpoints));
                }
                continue;
            }
            let window = if let Some(window) = &mut segment {
                if window.covariates.last().is_none_or(|(_, values)| values.as_slice() != event.covariates.as_slice()) {
                    window.covariates.push((event.end, event.covariates.to_vec()));
                }
                window
            } else {
                segment.insert(public_segment(event.end, event.covariates))
            };
            if let Some(trade) = event.trade {
                let kind = trade.hawkes_kind()?;
                let channel = plan
                    .channels
                    .iter()
                    .position(|spec| spec.kind == kind)
                    .ok_or("public fit is missing the observed trade channel")?;
                window.events.push((event.end, channel, trade.lots));
            }
            window.end = event.end;
            if event.end > window.start && segment_endpoints.last() != Some(&event.end) {
                segment_endpoints.push(event.end);
                receipt_times.push(event.end);
            }
            receive_times.push(event.receive_ns);
        }
        let is_open = last_run_open && index + 1 == runs.len();
        if is_open {
            last_sampled_trade_ns = previous_sample;
        }
        if let Some(window) = segment {
            if window.end > window.start {
                if is_open {
                    open_window_index = Some(windows.len());
                }
                windows.push(window);
                endpoints.push(segment_endpoints);
            } else if is_open {
                open_zero_duration = Some(window);
            }
        }
    }

    let split = crate::learning_window::split_of(receipt_times, holdout_fraction)?
        .ok_or("window too short for a covered batch train/held-out split")?;
    let time_resolution = crate::learning_window::timestamp_resolution_ns(receive_times.into_iter())?;
    let request = fitting::HawkesRequest {
        kinds: plan.channels.iter().map(|channel| channel.kind).collect(),
        windows,
        mark_edges: plan.mark_edges.clone(),
        cap_multiple: plan.cap_multiple,
        options: plan.options.clone(),
        split_time: split,
        time_resolution,
        covariates: 2,
        execution_latency: plan.execution_latency_seconds.unwrap_or(time_resolution),
    };
    let holdout_exposure_seconds = request
        .windows
        .iter()
        .map(|window| window.end - split.clamp(window.start, window.end))
        .sum();
    let fit = fitting::fit_hawkes_batches(&request, &endpoints)?;
    let open_segment = open_window_index
        .map(|index| &request.windows[index])
        .or(open_zero_duration.as_ref());
    let seed = if let (Some(parameters), Some(window)) = (&fit.parameters, open_segment) {
        use mm_core::joint::hawkes::{Mark, Memory};
        let mut memory = Memory::empty(parameters, window.start)?;
        for &(time, channel, quantity) in &window.events {
            if time > memory.time {
                memory.advance(parameters, time)?;
            }
            memory.excite(
                parameters,
                channel,
                &Mark {
                    quantity,
                    offset: 0,
                },
            )?;
        }
        memory.advance(parameters, window.end)?;
        let (_, values) = window
            .covariates
            .last()
            .ok_or("public seed lacks its covariate")?;
        Some((memory, [values[0], values[1]]))
    } else {
        None
    };
    Ok(PublicMarketFit {
        fit,
        split_time: split,
        holdout_exposure_seconds,
        time_resolution: request.time_resolution,
        plan_sha256: fingerprint(&(BATCH_OBSERVATION, &plan))?,
        seed,
        last_sampled_trade_ns,
    })
}

fn public_segment(start: f64, covariates: [f64; 2]) -> fitting::EventWindow {
    fitting::EventWindow {
        start,
        end: start,
        events: Vec::new(),
        warmup: Vec::new(),
        covariates: vec![(start, covariates.to_vec())],
    }
}

fn counts_match(calibration: &CountCalibration, channels: usize, events: usize) -> bool {
    calibration.is_calibrated()
        && calibration.channels.len() == channels
        && calibration.channels.iter().try_fold(0usize, |total, channel| {
            total.checked_add(channel.observed_marks)
        }) == Some(events)
}

fn prospective_score_is_calibrated(score: &ProspectiveScore, channels: usize) -> bool {
    let events = score
        .filter
        .stats
        .channels
        .iter()
        .map(|channel| channel.events)
        .sum::<u64>();
    match &score.filter.stats.count_calibration {
        Some(counts) => usize::try_from(events)
            .is_ok_and(|events| counts_match(counts, channels, events)),
        None => score
            .filter
            .stats
            .rescaling
            .mean_and_standard_error()
            .is_some_and(|(mean, error)| rescaled_mean_calibrated(mean, error)),
    }
}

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
    let window_sha256 =
        mm_core::joint::controller::fingerprint(&(WINDOW_FORMAT, policy.time_origin_ns, &runs))?;
    let fitted = fit_public_market(
        &runs,
        last_run_serial.is_some(),
        &policy.schema.trade_lots,
        policy.execution_latency_seconds,
        policy.holdout_fraction,
    )?;
    let mut fit = fitted.fit;
    let parameters = fit
        .parameters
        .take()
        .ok_or_else(|| format!("public Hawkes fit: {} ({})", fit.status, fit.note))?;
    // This fit only saw the reference-free warmup window. Fix its inactive weight
    // before seeding the online estimator that can subsequently learn a reference effect.
    let parameters = without_reference_market(parameters);
    let (Some(held_out), Some(poisson)) = (
        fit.holdout_log_likelihood,
        fit.holdout_poisson_log_likelihood,
    ) else {
        return Err("public Hawkes fit has no held-out score".into());
    };
    if !(held_out.is_finite() && poisson.is_finite()) || held_out <= poisson {
        return Err(format!(
            "public Hawkes fit does not beat its Poisson baseline ({held_out:e} against {poisson:e} over {} events)",
            fit.holdout_events,
        ));
    }
    let calibration = fit
        .holdout_batch_calibration
        .take()
        .filter(|calibration| counts_match(calibration, parameters.channels.len(), fit.holdout_events))
        .ok_or("public Hawkes fit fails held-out count calibration")?;
    if window_records == 0
        || fit.train_events == 0
        || fit.holdout_events == 0
        || !fitted.split_time.is_finite()
        || !fitted.holdout_exposure_seconds.is_finite()
        || fitted.holdout_exposure_seconds <= 0.0
        || !fitted.time_resolution.is_finite()
        || fitted.time_resolution <= 0.0
    {
        return Err("public Hawkes fit fails held-out coverage requirements".into());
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
        evidence: CandidateEvidence::Warmup(WarmupEvidence {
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
            holdout_rescaled_mean: None,
            holdout_rescaled_standard_error: None,
            holdout_rescaled_samples: None,
            holdout_count_calibration: Some(calibration),
            note: fit.note,
        }),
    };
    let mut filter = match fitted.seed {
        Some((memory, covariates)) => OnlineFilter::from_observed_state(
            &candidate.parameters,
            ONLINE_CLOCK,
            memory,
            &covariates,
            0,
        )?,
        None => OnlineFilter::new(&candidate.parameters, ONLINE_CLOCK)?,
    };
    filter.enable_batch_scoring();
    Ok(Scored {
        candidate,
        score: ProspectiveScore {
            filter,
            ordinal: last_run_serial,
            last_sampled_trade_ns: fitted.last_sampled_trade_ns,
            failure: None,
        },
    })
}

pub(super) fn lock_checkpoint(directory: &Path) -> Result<fs::File> {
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
    Ok(lock)
}

fn restore_checkpoint(
    config: &ConfigFile,
    policy: &PublicLearning,
    checkpoint: &str,
    contract: &str,
) -> Result<(PublicState, Recovery)> {
    let mut restored = PublicState::restore(
        &policy.directory,
        checkpoint,
        contract,
        &config.binding.contract.identity.instrument,
        policy.time_origin_ns,
        config.binding.contract.units().lot,
    )?;
    restored.0.official_mark = official_mark::Learning::restore(
        &policy.directory, checkpoint, restored.0.position.as_ref().map(|(sequence, hash, _)| CoreWatermark {
            sequence: *sequence, chain_hash: mm_core::journal::hex(hash),
        }),
    )?;
    if let Some(incumbent) = &restored.0.incumbent
        && matches!(
            incumbent.candidate.evidence,
            CandidateEvidence::Online(_)
        )
        && incumbent.candidate.prospective.is_none()
    {
        return Err("online incumbent lacks prospective scoring evidence".into());
    }
    Ok(restored)
}

fn authenticate_checkpoint(config: &ConfigFile, current: &PublicState) -> Result<()> {
    learner::authenticate_consumer_checkpoint(config, current.position.as_ref(), current.wal_position)?;
    current.official_mark.authenticate(config)?;
    if current.candidate_lineage_digest()? != current.candidate_lineage_sha256 {
        return Err("public checkpoint candidate lineage digest differs from its evidence".into());
    }
    Ok(())
}

/// The public market learner. Returns when a failure ends this worker.
pub fn serve(config: &ConfigFile) -> Result<()> {
    const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(30);
    config.validate()?;
    let policy = config
        .public_learning
        .as_ref()
        .ok_or("missing public learning policy")?;
    let directory = &policy.directory;
    let _lock = lock_checkpoint(directory)?;
    lower_priority();
    let contract = identity(policy, &config.binding)?;
    let spec = policy.spec()?;
    let instrument = config.binding.contract.identity.instrument.clone();
    let checkpoint = checkpoint_identity(policy, &config.binding)?;
    let (mut current, recovery) = restore_checkpoint(config, policy, &checkpoint, &contract)?;
    authenticate_checkpoint(config, &current)?;
    if recovery.checkpoint_loaded && current.position.is_some() {
        evidence_checkpoint::remove_stale_artifacts(
            directory,
            "public-state-v",
            ".json.gz",
            SNAPSHOT,
        )?;
        evidence_checkpoint::remove_stale_artifacts(
            directory,
            "official-mark-v",
            ".json.gz",
            official_mark::CHECKPOINT,
        )?;
    }
    // Finish an interrupted release only after checking the restored cut
    // against the current Trader chain in the first pass.
    let mut release_pending = true;
    let mut running: Option<std::thread::JoinHandle<Result<Scored>>> = None;
    let mut saved_at = Instant::now();
    let mut saved_sequence = current.position.as_ref().map_or(0, |position| position.0);
    let mut saved_position = current.wal_position;
    let checkpoint_bytes = match config.core_wal_checkpoint.every_bytes {
        0 => config.core_wal_reserves().0.max(config.maximum_record_bytes as u64),
        bytes => bytes,
    };
    let mut status_at = Instant::now();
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
                Ok(mut trainer) => {
                    let candidate = &trainer.candidate;
                    let learned = candidate.parameters.clone();
                    trainer.score.filter.enable_learning(&learned);
                    current.last_decision = Some(format!(
                        "adopted warmup law {} at record {}",
                        candidate.parameters_sha256, candidate.trained_through.sequence
                    ));
                    current.incumbent = Some(Incumbent {
                        candidate: candidate.clone(),
                    });
                    current.trainer = Some((trainer, learned));
                    current.runs = Default::default();
                    current.held = 0;
                    current.aggressors = [0; 2];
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
        let published_cut = if running.is_none() { CoreWatermark::read(config)? } else { None };
        if release_pending && current.position.is_some() && published_cut.is_none() {
            return Err("public learner release has no committed Core watermark".into());
        }
        if let Some(cut) = published_cut {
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
                current.advance(config, policy, &spec, &cut)?;
                changed = true;
            }
        }
        // Candidate and reference laws are frozen before prospective scoring.
        // Promote or reject only when a time-uniform likelihood-ratio bound
        // crosses its attempt-allocated threshold. Ambiguous evidence keeps
        // the challenger pending without a fixed record-count cutoff.
        if let Some(challenge) = current.challenger.take() {
            let incumbent = &current
                .incumbent
                .as_ref()
                .ok_or("public challenger lacks an incumbent")?
                .candidate;
            let incumbent_gain = challenge.incumbent_reference.log_likelihood();
            let full_gain = challenge.scored.score.log_likelihood();
            let ablated_gain = challenge.without_reference_market.score.log_likelihood();
            let poisson_gain = challenge.poisson_reference.score.log_likelihood();
            let challenger_attempt = current.promotions.checked_add(current.rejections)
                .ok_or("public challenger attempt counter overflow")?.max(1);
            let promotion_log_evidence_threshold = sequential_log_evidence_threshold(
                policy.statistical_confidence,
                challenger_attempt,
                8.0,
            )?;
            let finite_scores = [incumbent_gain, full_gain, ablated_gain, poisson_gain]
                .into_iter().all(f64::is_finite);
            let promotes_full = finite_scores
                && full_gain - incumbent_gain >= promotion_log_evidence_threshold
                && full_gain - poisson_gain >= promotion_log_evidence_threshold;
            let promotes_ablated = finite_scores
                && ablated_gain - incumbent_gain >= promotion_log_evidence_threshold
                && ablated_gain - poisson_gain >= promotion_log_evidence_threshold;
            let rejects_against_incumbent = finite_scores
                && incumbent_gain - full_gain >= promotion_log_evidence_threshold
                && incumbent_gain - ablated_gain >= promotion_log_evidence_threshold;
            let rejects_against_poisson = finite_scores
                && poisson_gain - full_gain >= promotion_log_evidence_threshold
                && poisson_gain - ablated_gain >= promotion_log_evidence_threshold;
            let irrecoverable = challenge.scored.score.failure.is_some()
                || challenge.incumbent_reference.failure.is_some()
                || challenge.without_reference_market.score.failure.is_some()
                || challenge.poisson_reference.score.failure.is_some()
                || challenge.scored.score.filter.stats.unsupported_events > 0
                || challenge.incumbent_reference.filter.stats.unsupported_events > 0
                || challenge.without_reference_market.score.filter.stats.unsupported_events > 0
                || challenge.poisson_reference.score.filter.stats.unsupported_events > 0;
            let full_is_calibrated = prospective_score_is_calibrated(
                &challenge.scored.score,
                challenge.scored.candidate.parameters.channels.len(),
            );
            let ablated_is_calibrated = prospective_score_is_calibrated(
                &challenge.without_reference_market.score,
                challenge.scored.candidate.parameters.channels.len(),
            );
            let use_reference = promotes_full && full_is_calibrated
                && (!promotes_ablated || !ablated_is_calibrated || full_gain >= ablated_gain);
            let selected = if use_reference {
                &challenge.scored.score
            } else {
                &challenge.without_reference_market.score
            };
            let promotion_ready = (promotes_full && full_is_calibrated)
                || (promotes_ablated && ablated_is_calibrated);
            let rejection_ready = rejects_against_incumbent || rejects_against_poisson || irrecoverable;
            if !promotion_ready && !rejection_ready {
                current.challenger = Some(challenge);
            } else {
                let reference = &challenge.incumbent_reference;
                let ablated = &challenge.without_reference_market.score;
                let challenger_gain = selected.log_likelihood();
                let poisson = &challenge.poisson_reference.score;
                let scored_events: u64 = challenge
                    .scored
                    .score
                    .filter
                    .stats
                    .channels
                    .iter()
                    .map(|c| c.events)
                    .sum();
                let candidate_stats = &selected.filter.stats;
                let comparable = |filter: &OnlineFilter, failed: bool| {
                    let stats = &filter.stats;
                    !failed
                        && stats.unsupported_events == 0
                        && stats.watermark == candidate_stats.watermark
                        && stats.exposure_seconds == candidate_stats.exposure_seconds
                        && stats.channels.len() == candidate_stats.channels.len()
                        && stats
                            .channels
                            .iter()
                            .zip(&candidate_stats.channels)
                            .all(|(left, right)| left.events == right.events)
                        && stats.covered_intervals == candidate_stats.covered_intervals
                        && stats.reordered == candidate_stats.reordered
                        && stats.rescaling.samples == candidate_stats.rescaling.samples
                        && stats.count_calibration.as_ref().map(|counts| (counts.batches, counts.empty_batches))
                            == candidate_stats.count_calibration.as_ref().map(|counts| (counts.batches, counts.empty_batches))
                };
                let rescaling = candidate_stats.rescaling.mean_and_standard_error();
                let calibrated = match &candidate_stats.count_calibration {
                    Some(counts) => usize::try_from(scored_events).is_ok_and(|events| {
                        counts_match(counts, candidate_stats.channels.len(), events)
                    }),
                    None => rescaling.is_some_and(|(mean, error)| rescaled_mean_calibrated(mean, error)),
                };
                let usable = challenge.scored.score.failure.is_none()
                    && comparable(&challenge.scored.score.filter, challenge.scored.score.failure.is_some())
                    && comparable(&reference.filter, reference.failure.is_some())
                    && comparable(&poisson.filter, poisson.failure.is_some())
                    && comparable(&ablated.filter, ablated.failure.is_some())
                    && calibrated
                    && candidate_stats.exposure_seconds > 0.0
                    && candidate_stats.unsupported_events == 0
                    && scored_events > 0
                    && [poisson_gain, incumbent_gain, challenger_gain, ablated_gain]
                        .into_iter()
                        .all(f64::is_finite);
                let batches = candidate_stats.count_calibration.as_ref().map(|counts| counts.batches);
                let verdict = format!(
                    "challenger {} against candidate {} on {} later scored events ({} unsupported): log-likelihood {challenger_gain:.3} against incumbent {incumbent_gain:.3} and Poisson {poisson_gain:.3}, full model {full_gain:.3}, reference market coefficient zeroed {ablated_gain:.3}, count batches {batches:?}, calibrated {calibrated}",
                    challenge.scored.candidate.parameters_sha256,
                    incumbent.parameters_sha256,
                    scored_events,
                    challenge.scored.score.filter.stats.unsupported_events,
                );
                if usable && (promotes_full || promotes_ablated)
                    && challenger_gain - incumbent_gain >= promotion_log_evidence_threshold
                    && challenger_gain - poisson_gain >= promotion_log_evidence_threshold
                {
                    let (sequence, hash, _) = current
                        .position
                        .as_ref()
                        .ok_or("scored candidate has no WAL cut")?;
                    let mut scored = challenge.scored;
                    if !use_reference {
                        scored.candidate.parameters = challenge.without_reference_market.candidate.parameters;
                        scored.candidate.parameters_sha256 = fingerprint(&scored.candidate.parameters)?;
                        scored.score = challenge.without_reference_market.score;
                    }
                    let CandidateEvidence::Online(OnlineEvidence {
                        exposure_seconds, ..
                    }) = &scored.candidate.evidence
                    else {
                        return Err("public challenger lacks online training evidence".into());
                    };
                    scored.candidate.prospective = Some(ProspectiveEvidence {
                        reference_parameters_sha256: incumbent.parameters_sha256.clone(),
                        reference_parameters: incumbent.parameters.clone(),
                        scored_through: CoreWatermark {
                            sequence: *sequence,
                            chain_hash: mm_core::journal::hex(hash),
                        },
                        last_observation_sequence: scored.score.filter.stats.watermark,
                        scoring_origin_time: challenge.scoring_origin_time,
                        records: current.collected - challenge.collected_start,
                        events: scored_events,
                        exposure_seconds: scored.score.filter.stats.exposure_seconds,
                        rescaled_mean: rescaling,
                        rescaled_samples: scored.score.filter.stats.rescaling.samples,
                        count_calibration: scored.score.filter.stats.count_calibration.clone(),
                        candidate_log_likelihood: challenger_gain,
                        reference_log_likelihood: incumbent_gain,
                        promotion_log_evidence_threshold,
                        with_reference_market_log_likelihood: full_gain,
                        without_reference_market_log_likelihood: ablated_gain,
                        poisson_parameters_sha256: poisson.filter.stats.parameters_sha256.clone(),
                        poisson_parameters: challenge.poisson_reference.candidate.parameters,
                        poisson_training_events: challenge.poisson_training_events,
                        poisson_training_exposure: *exposure_seconds,
                        poisson_log_likelihood: poisson_gain,
                    });
                    // advance authenticated the scoring suffix before applying
                    // it. Restored branches were verified before consuming new facts.
                    current.incumbent = Some(Incumbent {
                        candidate: scored.candidate,
                    });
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
            && let Some(slot) = super::try_background_work(&config.core_wal)?
        {
            let training_position = current
                .wal_position
                .ok_or("public warmup cut has no WAL bookmark")?;
            let runs = current.window();
            let last_run_serial = current
                .runs
                .back()
                .filter(|run| {
                    !run.events.is_empty()
                        && current.gate.as_ref().is_some_and(Assembler::has_open_run)
                })
                .map(|_| current.run_serial);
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
                        let _slot = slot;
                        fit(
                            &policy,
                            &contract,
                            &instrument,
                            runs,
                            cut,
                            training_position,
                            last_run_serial,
                        )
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
            && let Some(memory) = &seed.score.filter.stats.memory
            && let Some(estimator) = &seed.score.filter.stats.estimator
            && let Some((poisson_training_events, poisson_training_exposure)) =
                seed.score.filter.completed_learning_sample()
        {
            let identity = mm_core::joint::controller::fingerprint(learned)?;
            if identity != incumbent.candidate.parameters_sha256 {
                let candidate = MarketCandidate {
                    version: seed.candidate.version,
                    instrument: seed.candidate.instrument.clone(),
                    learner_contract: seed.candidate.learner_contract.clone(),
                    time_origin_ns: seed.candidate.time_origin_ns,
                    parameters: learned.clone(),
                    parameters_sha256: identity,
                    trained_through: CoreWatermark {
                        sequence: *sequence,
                        chain_hash: mm_core::journal::hex(hash),
                    },
                    training_position: current
                        .wal_position
                        .ok_or("public challenger cut has no WAL bookmark")?,
                    evidence: CandidateEvidence::Online(OnlineEvidence {
                        seed_parameters_sha256: seed.candidate.parameters_sha256.clone(),
                        seed_parameters: seed.candidate.parameters.clone(),
                        seed_cut: seed.candidate.trained_through.clone(),
                        seed_position: seed.candidate.training_position,
                        updates: estimator.updates,
                        exposure_seconds: poisson_training_exposure,
                    }),
                    prospective: None,
                };
                // Freeze the training-count Poisson baseline before any scoring record.
                let poisson = poisson_reference_parameters(
                    candidate.parameters.clone(),
                    &poisson_training_events,
                    poisson_training_exposure,
                )?;
                let filter = &seed.score.filter;
                let poisson_filter = filter.prospective_from(&poisson, ONLINE_CLOCK)?;
                let incumbent_filter =
                    filter.prospective_from(&incumbent.candidate.parameters, ONLINE_CLOCK)?;
                let challenger_filter =
                    filter.prospective_from(&candidate.parameters, ONLINE_CLOCK)?;
                let ablated = without_reference_market(candidate.parameters.clone());
                let ablated_filter = filter.prospective_from(&ablated, ONLINE_CLOCK)?;
                current.challenger = Some(Challenge {
                    poisson_training_events,
                    without_reference_market: Scored {
                        candidate: PoissonReference { parameters: ablated },
                        score: ProspectiveScore::from_seed(ablated_filter, &seed.score),
                    },
                    poisson_reference: Scored {
                        candidate: PoissonReference {
                            parameters: poisson,
                        },
                        score: ProspectiveScore::from_seed(poisson_filter, &seed.score),
                    },
                    incumbent_reference: ProspectiveScore::from_seed(incumbent_filter, &seed.score),
                    collected_start: current.collected,
                    scoring_origin_time: memory.time,
                    scored: Scored {
                        candidate,
                        score: ProspectiveScore::from_seed(challenger_filter, &seed.score),
                    },
                });
                decided = true;
            }
            current.fitted_at = current.collected;
            changed = true;
        }
        checkpoint_pending |= changed;
        status_pending |= changed;
        let sequence = current.position.as_ref().map_or(0, |position| position.0);
        let record_budget = config.core_wal_checkpoint.every_records;
        let required_save = decided || (checkpoint_pending && (release_pending || saved_sequence == 0
            || (record_budget > 0 && sequence.saturating_sub(saved_sequence) >= record_budget)
            || current.wal_position.zip(saved_position).is_some_and(|(position, saved)| {
                position.checkpoint_due_after(saved, checkpoint_bytes)
            })));
        if required_save || (checkpoint_pending && saved_at.elapsed() >= CHECKPOINT_INTERVAL) {
            let slot = if required_save { None } else { super::try_background_work(&config.core_wal)? };
            if required_save || slot.is_some() {
                current.save(directory, &checkpoint, &contract)?;
                release_pending = false;
                checkpoint_pending = false;
                saved_at = Instant::now();
                saved_sequence = sequence;
                saved_position = current.wal_position;
            }
        }
        if release_pending {
            current.release_checkpoint(directory, &checkpoint, &contract)?;
            release_pending = false;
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
