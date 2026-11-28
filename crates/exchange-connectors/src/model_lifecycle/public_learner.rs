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

/// Verify the evidence cuts against the chain from the earliest retained
/// training bookmark through the requested checkpoint.
fn verify_candidate_lineage(
    wal: &Path,
    maximum_record_bytes: usize,
    candidates: &[&MarketCandidate],
    checkpoint_cut: &CoreWatermark,
    release_cut: Option<&CoreWatermark>,
) -> Result<Option<(ReadPosition, Option<ReadPosition>)>> {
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
    let mut checkpoint_position = None;
    let mut release_position = None;
    for (cut, bookmark) in cuts {
        let expected_hash = mm_core::journal::parse_hex(&cut.chain_hash)
            .ok_or("invalid candidate WAL hash")?;
        advance_lineage(&mut reader, cut.sequence)?;
        if reader.head().1 != expected_hash {
            return Err("candidate WAL cut does not match the retained chain".into());
        }
        let reached_position = reader.position();
        if bookmark.is_some_and(|bookmark| bookmark != reached_position) {
            return Err("candidate WAL bookmark does not match the retained frame".into());
        }
        if cut.sequence == checkpoint_cut.sequence {
            checkpoint_position = Some(reached_position);
        }
        if release_cut.is_some_and(|release| cut.sequence == release.sequence) {
            release_position = Some(reached_position);
        }
    }
    Ok(Some((
        checkpoint_position.ok_or("candidate lineage has no verified checkpoint bookmark")?,
        release_position,
    )))
}

fn advance_lineage(reader: &mut mm_core::journal::RecordReader, target: u64) -> Result<()> {
    while reader.head().0 - 1 < target {
        if !reader.verify_successor()? {
            return Err("candidate WAL ancestry ends before its evidence cut".into());
        }
    }
    Ok(())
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
struct Scored<C = MarketCandidate> {
    candidate: C,
    #[serde(flatten)]
    score: ProspectiveScore,
}

#[derive(Serialize, Deserialize)]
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
            if !record.continuous_trade_time(&mut self.last_sampled_trade_ns) {
                if let Some(parameters) = learned.as_deref_mut()
                    && let Err(reason) = self.filter.finish_learning_interval(parameters)
                {
                    self.failure = Some(reason);
                    return;
                }
                self.filter.interrupt();
                self.filter.stats.rescaling.unresolved_times = true;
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
            && let Err(reason) = self.filter.collect_learning_events(parameters, time, events)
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
    poisson_reference: Scored<PoissonReference>,
    collected_start: u64,
    scoring_origin_time: f64,
    /// Training counts used to freeze the independent Poisson comparison.
    poisson_training_events: Vec<u64>,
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

/// Published law and qualification. The existing candidate envelope lets
/// restore skip the retired filter fields in older checkpoints.
#[derive(Serialize, Deserialize)]
struct Incumbent {
    candidate: MarketCandidate,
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
    /// Binds the candidates verified at this checkpoint to its physical cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    candidate_lineage_sha256: Option<String>,
    /// The session's ingestion gates. It holds no records: each accepted
    /// one is taken out as a `PublicEvent` at once.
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
            "public-release-anchor-v1", identity, contract, cut, position, candidate,
        ))
    }
}

impl Committed<serde::de::IgnoredAny> {
    pub(super) fn retention_floor(&self, request_sequence: Option<u64>) -> Result<u64> {
        if self.incumbent.is_none() {
            return Err("pinned public release lacks its candidate".into());
        }
        let (Some(_), Some(request)) = (&self.anchor, request_sequence) else {
            // A pending migration must keep all of its remaining evidence.
            return Ok(0);
        };
        let checkpoint = self.checkpoint_cut.as_ref().ok_or("public anchor has no WAL cut")?;
        Ok(checkpoint.sequence.min(request))
    }
}

impl Committed {
    pub(super) fn read(policy: &PublicLearning) -> Result<Self> {
        learner::read(&policy.directory.join(COMMITTED))?
            .ok_or_else(|| "awaiting a committed public learner publication".into())
    }

    pub(super) fn has_anchor(&self) -> bool {
        self.anchor.is_some()
    }

    pub(super) fn migrate_release_anchor(
        &mut self,
        config: &ConfigFile,
        policy: &PublicLearning,
        cut: &CoreWatermark,
        request_position: Option<ReadPosition>,
    ) -> Result<ReadPosition> {
        self.check_request(policy, &config.binding, cut)?;
        let candidate = self.incumbent.as_ref().ok_or("public release lacks its candidate")?;
        let checkpoint = self.checkpoint_cut.as_ref().ok_or("public release lacks its checkpoint cut")?;
        let (position, verified_request) = verify_candidate_lineage(
            &config.core_wal, config.maximum_record_bytes, &[candidate], checkpoint, Some(cut),
        )?.ok_or("public release migration found no candidate lineage")?;
        let verified_request = verified_request.ok_or("public release migration found no request bookmark")?;
        if request_position.is_some_and(|saved| saved != verified_request) {
            return Err("pinned public release bookmark does not match the retained frame".into());
        }
        let sha256 = PublicationAnchor::digest(
            &self.checkpoint_identity, &self.learner_contract, checkpoint, position, candidate,
        )?;
        if let Some(anchor) = &self.anchor
            && (anchor.position != position || anchor.sha256 != sha256)
        {
            return Err("pinned public release anchor differs from its evidence".into());
        }
        self.anchor = Some(PublicationAnchor { position, sha256 });
        Ok(verified_request)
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

/// Inputs frozen with a lifecycle build request.
pub(super) struct ReleaseSource {
    pub policy: PublicLearning,
    pub wal: PathBuf,
    pub maximum_record_bytes: usize,
    pub cut: CoreWatermark,
    pub published: Committed,
    pub request_position: ReadPosition,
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
        let anchor = published.anchor.ok_or("public release requires migrate-public-checkpoint")?;
        let expected = PublicationAnchor::digest(
            &published.checkpoint_identity,
            &published.learner_contract,
            &checkpoint,
            anchor.position,
            &candidate,
        )?;
        if expected != anchor.sha256 {
            return Err("public release anchor differs from the committed candidate".into());
        }
        let request_position = self.request_position;
        let (first, first_position, last, last_position) = if self.cut.sequence < checkpoint.sequence {
            (&self.cut, request_position, &checkpoint, anchor.position)
        } else {
            (&checkpoint, anchor.position, &self.cut, request_position)
        };
        let first_hash = mm_core::journal::parse_hex(&first.chain_hash)
            .ok_or("invalid public release anchor WAL hash")?;
        let last_hash = mm_core::journal::parse_hex(&last.chain_hash)
            .ok_or("invalid public release terminal WAL hash")?;
        let mut reader = mm_core::journal::Journal::reader_after_position(
            &self.wal, self.maximum_record_bytes, first_position, (first.sequence, first_hash),
        )?;
        advance_lineage(&mut reader, last.sequence)?;
        if reader.head().1 != last_hash || reader.position() != last_position {
            return Err("public release WAL cuts do not match the same retained chain".into());
        }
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
                (&challenge.scored.candidate, Some(&challenge.scored.score.filter))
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
        if let Err(reason) = gate.push_public(state, batch) {
            gate.end(&format!("rejected batch: {reason}"));
        }
        let lot = state.config.contract.units().lot;
        let warming_up = self.incumbent.is_none();
        let pieces = gate.take_public(imbalance_axis, &batch.frame, lot)?;
        let coverage_open = gate.has_open_run();
        for piece in pieces {
            if !piece.continues || self.run_serial == 0 {
                self.run_serial += 1;
                if warming_up {
                    // A run that never held a record leaves nothing behind.
                    if self.runs.back().is_some_and(|run| run.events.is_empty()) {
                        self.runs.pop_back();
                    }
                    self.runs.push_back(PublicRun {
                        start: piece.start,
                        start_imbalance: None,
                        start_sampled_trade_ns: None,
                        events: Default::default(),
                    });
                }
            }
            if let Some(event) = piece.event {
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
                    challenge.poisson_reference.score.observe(
                        &challenge.poisson_reference.candidate.parameters,
                        &event,
                        ordinal,
                        batch.record_sequence,
                        None,
                    );
                }
                if warming_up {
                    let run = self.runs.back_mut().ok_or("public window has no open run")?;
                    self.held += 1;
                    for (count, observed) in self.aggressors.iter_mut().zip(event.aggressor_counts()) {
                        *count += observed;
                    }
                    Arc::make_mut(&mut run.events).push_back(event);
                }
            }
        }
        if !coverage_open {
            self.interrupt_scores()?;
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
                if matches!(event, Event::BookInvalid { .. }) {
                    if let Some(gate) = &mut self.gate {
                        gate.end("canonical_book_invalid");
                    }
                    if let Err(reason) = self.interrupt_scores() {
                        failure.get_or_insert(reason);
                    }
                    return Ok(());
                }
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
                || run.start_imbalance.is_some_and(|value| !value.is_finite())
                || run.start_sampled_trade_ns.is_some_and(|sample|
                    mm_core::joint::belief_qvi::model_time(time_origin_ns, sample)
                        .is_ok_and(|time| time > run.start))
            {
                return Err("invalid public checkpoint run boundary".into());
            }
            let mut previous = run.start;
            for event in run.events.iter() {
                let time = mm_core::joint::belief_qvi::model_time(time_origin_ns, event.receive_ns)?;
                if time != event.end
                    || event.end < previous
                    || event.imbalance.is_some_and(|value| !value.is_finite())
                    || event.sampled_receive_ns.is_some_and(|sampled| sampled > event.receive_ns)
                    || event.trade.is_some_and(|trade| {
                        !matches!(trade.side, -1 | 1)
                            || trade.price_atoms <= 0
                            || trade.lots <= 0
                            || trade.normal_quantity_atoms.is_some_and(|quantity| {
                                trade.lots.checked_mul(lot)
                                    .is_none_or(|total| !(0..=total).contains(&quantity))
                            })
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
            for (candidate, filter) in current.checkpoint_candidates() {
                candidate.parameters.validate(0.0, 10000)?;
                if candidate.parameters_sha256
                    != mm_core::joint::controller::fingerprint(&candidate.parameters)?
                    || candidate.trained_through.sequence > *sequence
                    || mm_core::journal::parse_hex(&candidate.trained_through.chain_hash)
                        .is_none()
                    || (candidate.trained_through.sequence == *sequence
                        && candidate.trained_through.chain_hash
                            != mm_core::journal::hex(position_hash))
                    || candidate.instrument != instrument
                    || candidate.learner_contract != contract
                    || candidate.time_origin_ns != time_origin_ns
                {
                    return Err("public learner candidate identity or cut mismatch".into());
                }
                if candidate.version != CANDIDATE_VERSION {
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
                } = &candidate.evidence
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
                } = &candidate.evidence
                {
                    seed_parameters.validate(0.0, 10000)?;
                    if *seed_parameters_sha256
                        != mm_core::joint::controller::fingerprint(seed_parameters)?
                        || seed_parameters.beta != candidate.parameters.beta
                        || seed_parameters.channels.len()
                            != candidate.parameters.channels.len()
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
                            != mm_core::joint::controller::fingerprint(&evidence.poisson_parameters)?
                        || evidence.poisson_parameters_sha256
                            != mm_core::joint::controller::fingerprint(&expected_poisson)?
                        || !matches!(&candidate.evidence, CandidateEvidence::Online { exposure_seconds, .. } if *exposure_seconds == evidence.poisson_training_exposure)
                        || evidence.scored_through.sequence > *sequence
                        || (evidence.scored_through.sequence == *sequence
                            && evidence.scored_through.chain_hash
                                != mm_core::journal::hex(position_hash))
                        || evidence.scored_through.sequence
                            <= candidate.trained_through.sequence
                        || evidence.last_observation_sequence > evidence.scored_through.sequence
                        || evidence.last_observation_sequence
                            <= candidate.trained_through.sequence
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
                        || !evidence.poisson_log_likelihood.is_finite()
                        || evidence.candidate_log_likelihood <= evidence.poisson_log_likelihood
                        || evidence.candidate_log_likelihood <= evidence.reference_log_likelihood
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
                let CandidateEvidence::Online { exposure_seconds, .. } = &candidate.evidence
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
                    &incumbent.candidate.parameters, ONLINE_CLOCK, *sequence,
                )?;
                challenge.poisson_reference.score.filter.validate_checkpoint(
                    &poisson.parameters, ONLINE_CLOCK, *sequence,
                )?;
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
        evidence_checkpoint::publish_state(directory, SNAPSHOT, checkpoint, self)?;
        self.publish_committed(directory, checkpoint, contract)?;
        // Keep the genesis prefix until the first candidate and its durable
        // lineage are available. The publication precedes the new watermark.
        let floor = self.candidate_lineage_sha256.as_ref().and_then(|_| {
            self.position.as_ref().map(|(sequence, _, _)| *sequence)
        });
        let bookmark = self
            .position
            .as_ref()
            .and_then(|(sequence, hash, _)| Some((*sequence, *hash, self.wal_position?)));
        learner::acknowledge(directory, contract, bookmark, floor)
    }

    fn publish_committed(&self, directory: &Path, checkpoint: &str, contract: &str) -> Result<()> {
        let checkpoint_cut = self
            .position
            .as_ref()
            .map(|(sequence, hash, _)| CoreWatermark {
                sequence: *sequence,
                chain_hash: mm_core::journal::hex(hash),
            });
        let incumbent = self.incumbent.as_ref().map(|incumbent| &incumbent.candidate);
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
                candidate: self.incumbent.as_ref().map(|incumbent| &incumbent.candidate),
                trainer_online: self.trainer.as_ref().map(|(trainer, _)| &trainer.score.filter.stats),
                challenger: self.challenger.as_ref().map(|c| &c.scored.candidate),
                challenger_online: self.challenger.as_ref().map(|c| &c.scored.score.filter.stats),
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
    let window_sha256 = mm_core::joint::controller::fingerprint(
        &(WINDOW_FORMAT, policy.time_origin_ns, &runs),
    )?;
    let fitted = crate::release_builder::fit_public_market(
        &runs,
        &policy.schema.trade_lots,
        policy.execution_latency_seconds,
        policy.holdout_fraction,
    )?;
    let mut fit = fitted.fit;
    let parameters = fit
        .parameters
        .take()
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
        for event in run.events.iter() {
            let time = event.end;
            if memory.as_ref().is_some_and(|state| time < state.time) {
                memory = None;
                imbalance = None;
                last_sampled_trade_ns = None;
            }
            if event.trade.is_some() && !event.continuous_trade_time(&mut last_sampled_trade_ns) {
                memory = None;
                imbalance = None;
                continue;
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
        score: ProspectiveScore {
            filter,
            ordinal: last_run_serial,
            last_sampled_trade_ns,
            failure: None,
        },
    })
}

fn candidate_path(directory: &Path, candidate: &MarketCandidate) -> PathBuf {
    directory.join(format!(
        "market-candidate-{:020}-{}.json",
        candidate.trained_through.sequence,
        &candidate.parameters_sha256[..16]
    ))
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
    let restored = PublicState::restore(
        &policy.directory,
        checkpoint,
        contract,
        &config.binding.contract.identity.instrument,
        policy.time_origin_ns,
        config.binding.contract.units().lot,
    )?;
    if let Some(incumbent) = &restored.0.incumbent
        && matches!(incumbent.candidate.evidence, CandidateEvidence::Online { .. })
        && incumbent.candidate.prospective.is_none()
    {
        return Err("online incumbent lacks prospective scoring evidence".into());
    }
    Ok(restored)
}

fn authenticate_checkpoint(config: &ConfigFile, current: &PublicState) -> Result<()> {
    if current.candidate_lineage_sha256.is_none() {
        if current.checkpoint_candidates().next().is_some() {
            return Err("public checkpoint requires migrate-public-checkpoint before startup".into());
        }
        return Ok(());
    }
    if current.candidate_lineage_digest()? != current.candidate_lineage_sha256 {
        return Err("public checkpoint candidate lineage digest differs from its evidence".into());
    }
    let (sequence, hash, _) = current.position.as_ref().ok_or("public checkpoint lacks its WAL cut")?;
    let bookmark = current.wal_position.ok_or("public checkpoint lacks its WAL bookmark")?;
    mm_core::journal::Journal::reader_after_position(
        &config.core_wal,
        config.maximum_record_bytes,
        bookmark,
        (*sequence, *hash),
    )?;
    Ok(())
}

/// Seal a legacy candidate lineage while the Learner is stopped.
pub fn migrate_checkpoint(config: &ConfigFile) -> Result<()> {
    config.validate()?;
    let policy = config.public_learning.as_ref().ok_or("missing public learning policy")?;
    let directory = &policy.directory;
    let _lock = lock_checkpoint(directory)?;
    let contract = identity(policy, &config.binding)?;
    let checkpoint = checkpoint_identity(policy, &config.binding)?;
    let (mut current, recovery) = restore_checkpoint(config, policy, &checkpoint, &contract)?;
    learner::migrate_pinned_public_input(config, policy)?;
    if !recovery.checkpoint_loaded {
        return Ok(());
    }
    if current.checkpoint_candidates().next().is_none() {
        return authenticate_checkpoint(config, &current);
    }
    if current.candidate_lineage_sha256.is_some() {
        authenticate_checkpoint(config, &current)?;
    } else {
        let (sequence, hash, _) = current.position.as_ref().ok_or("public checkpoint lacks its WAL cut")?;
        let cut = CoreWatermark {
            sequence: *sequence,
            chain_hash: mm_core::journal::hex(hash),
        };
        let candidates: Vec<_> = current.checkpoint_candidates()
            .map(|(candidate, _)| candidate)
            .collect();
        let (verified, _) = verify_candidate_lineage(
            &config.core_wal, config.maximum_record_bytes, &candidates, &cut, None,
        )?.ok_or("public checkpoint migration found no candidate lineage")?;
        if current.wal_position.is_some_and(|saved| saved != verified) {
            return Err("public checkpoint WAL bookmark does not match the retained frame".into());
        }
        current.wal_position = Some(verified);
    }
    current.save(directory, &checkpoint, &contract)
}

/// The public market learner. Returns when a failure ends this worker.
pub fn serve(config: &ConfigFile, poll: Duration) -> Result<()> {
    if poll.is_zero() {
        return Err("learner poll interval must be positive".into());
    }
    config.validate()?;
    let policy = config.public_learning.as_ref().ok_or("missing public learning policy")?;
    let directory = &policy.directory;
    let _lock = lock_checkpoint(directory)?;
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
    let (mut current, recovery) = restore_checkpoint(config, policy, &checkpoint, &contract)?;
    authenticate_checkpoint(config, &current)?;
    // Repair publication after a crash between checkpoint commit and publication.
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
                Ok(mut trainer) => {
                    let candidate = &trainer.candidate;
                    publish_json(&candidate_path(directory, candidate), candidate)?;
                    let learned = candidate.parameters.clone();
                    trainer.score.filter.enable_learning(&learned);
                    current.last_decision = Some(format!(
                        "adopted warmup law {} at record {}",
                        candidate.parameters_sha256,
                        candidate.trained_through.sequence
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
                let incumbent = &current
                    .incumbent
                    .as_ref()
                    .ok_or("public challenger lacks an incumbent")?
                    .candidate;
                let reference = &challenge.incumbent_reference;
                let incumbent_gain = reference.log_likelihood();
                let challenger_gain = challenge.scored.score.log_likelihood();
                let poisson = &challenge.poisson_reference.score;
                let poisson_gain = poisson.log_likelihood();
                let scored_events: u64 = challenge
                    .scored
                    .score
                    .filter
                    .stats
                    .channels
                    .iter()
                    .map(|c| c.events)
                    .sum();
                let candidate_stats = &challenge.scored.score.filter.stats;
                let comparable = |filter: &OnlineFilter, failed: bool| {
                    let stats = &filter.stats;
                    !failed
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
                let usable = challenge.scored.score.failure.is_none()
                    && comparable(&reference.filter, reference.failure.is_some())
                    && comparable(&poisson.filter, poisson.failure.is_some())
                    && calibrated
                    && candidate_stats.exposure_seconds > 0.0
                    && candidate_stats.unsupported_events == 0
                    && scored_events > 0
                    && [poisson_gain, incumbent_gain, challenger_gain].into_iter().all(f64::is_finite);
                let verdict = format!(
                    "challenger {} against candidate {} on {} later scored events ({} unsupported): log-likelihood {challenger_gain:.3} against incumbent {incumbent_gain:.3} and Poisson {poisson_gain:.3}, time-rescaling {rescaling:?}",
                    challenge.scored.candidate.parameters_sha256,
                    incumbent.parameters_sha256,
                    scored_events,
                    challenge.scored.score.filter.stats.unsupported_events,
                );
                if usable && challenger_gain > incumbent_gain && challenger_gain > poisson_gain {
                    let (sequence, hash, _) = current
                        .position
                        .as_ref()
                        .ok_or("scored candidate has no WAL cut")?;
                    let mut scored = challenge.scored;
                    let CandidateEvidence::Online { exposure_seconds, .. } =
                        &scored.candidate.evidence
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
                        candidate_log_likelihood: challenger_gain,
                        reference_log_likelihood: incumbent_gain,
                        poisson_parameters_sha256: poisson.filter.stats.parameters_sha256.clone(),
                        poisson_parameters: challenge.poisson_reference.candidate.parameters,
                        poisson_training_events: challenge.poisson_training_events,
                        poisson_training_exposure: *exposure_seconds,
                        poisson_log_likelihood: poisson_gain,
                    });
                    // advance authenticated the scoring suffix before applying
                    // it. Restored branches were verified before consuming new facts.
                    publish_json(
                        &candidate_path(directory, &scored.candidate),
                        &scored.candidate,
                    )?;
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
        {
            let training_position = current.wal_position
                .ok_or("public warmup cut has no WAL bookmark")?;
            let runs = current.window();
            let last_run_serial = current
                .runs
                .back()
                .filter(|run| {
                    !run.events.is_empty() && current.gate.as_ref().is_some_and(Assembler::has_open_run)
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
                    evidence: CandidateEvidence::Online {
                        seed_parameters_sha256: seed.candidate.parameters_sha256.clone(),
                        seed_parameters: seed.candidate.parameters.clone(),
                        seed_cut: seed.candidate.trained_through.clone(),
                        seed_position: seed.candidate.training_position,
                        updates: estimator.updates,
                        exposure_seconds: poisson_training_exposure,
                    },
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
                let incumbent_filter = filter.prospective_from(&incumbent.candidate.parameters, ONLINE_CLOCK)?;
                let challenger_filter = filter.prospective_from(&candidate.parameters, ONLINE_CLOCK)?;
                current.challenger = Some(Challenge {
                    poisson_training_events,
                    poisson_reference: Scored {
                        candidate: PoissonReference { parameters: poisson },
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
