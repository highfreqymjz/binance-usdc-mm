//! Every closed interval trains the current filter. A scored public trade
//! closes a publication opportunity. Publish the latest valid joint estimate
//! atomically after both aggressor directions have prospective observations.
//! Book-only intervals feed that estimate without rebuilding a law per update.
use super::*;
use crate::learning_window::{PublicEvent, PublicRun, Spec};
use mm_core::{
    control::model::MarketSupport,
    joint::{
        controller::fingerprint,
        fitting,
        hawkes::{EventKind, Parameters},
        online::OnlineFilter,
    },
};

pub(in crate::model_lifecycle) mod official_mark;

const WINDOW_FORMAT: &str = "joint-ladder-touch-v7";
const BATCH_OBSERVATION: &str = "joint-ladder-packets-v9";
pub(super) const STATUS: &str = "public-learner.json";
pub(super) const STATUS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
const CANDIDATE_VERSION: u32 = 49;
const ONLINE_CLOCK: &str = "local-monotonic-receive-time";


/// What public market learning observes and how much of it it keeps. Every
/// value is the operator's declaration of an observation contract or a
/// resource bound; none is an economic scope.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicLearning {
    /// Fixed origin of the model clock (ns).
    pub time_origin_ns: u64,
}

impl PublicLearning {
    /// The window spec, its Mark support derived from the exchange's price
    /// rules (`MarketSupport::of_limits`).
    pub(crate) fn spec(&self, limits: &mm_core::rules::LimitRules) -> Result<crate::learning_window::Spec> {
        let spec = Spec {
            time_origin_ns: self.time_origin_ns,
            support: MarketSupport::of_limits(limits)?,
        };
        spec.validate()?;
        Ok(spec)
    }
}

/// Bind live learning to this policy and deployment.
pub(crate) fn identity(policy: &PublicLearning, binding: &Binding) -> Result<String> {
    mm_core::joint::controller::fingerprint(&("public-market-learner", policy, binding))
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
    pub evidence: CandidateEvidence,
    pub prospective: Option<ProspectiveEvidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProspectiveEvidence {
    pub channel_events: Vec<u64>,
    pub scored_through: CoreWatermark,
    pub events: u64,
    pub exposure_seconds: f64,
    pub log_likelihood: f64,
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
    pub(super) shape_null: Vec<Vec<f64>>,
    pub(super) shape_covariance: Vec<Vec<f64>>,
    window_sha256: String,
    window_records: u64,
    /// Receipt span of the fitted window (ns), for training diagnostics.
    window_ns: u64,
    /// Records the memory bound evicted before this fit: the window covers
    /// only what it still held.
    window_evicted_records: u64,
    plan_sha256: String,
    time_resolution: f64,
    train_events: usize,
    train_packets: usize,
    note: String,
    /// The mark bins of this fit and the evidence that chose them.
    mark_bins: MarkBins,
    /// The fit's objective evaluations, the CPU time its thread spent on it
    /// (ns; None where the host gives no thread clock) and why its search
    /// ended: converged, at its time budget (`FitJob::deadline`), or on a
    /// refused resource. A fit stopped early is its best point, a valid law
    /// that goes through the same trial as any other.
    fit_evaluations: usize,
    fisher_rank: usize,
    dimension: usize,
    backtracks: usize,
    fit_cpu_ns: Option<u64>,
    fit_termination: mm_core::joint::numeric::Termination,
}

/// The mark law's bins (final design §3, §7: no fixed bins). Each fit
/// builds the bins of every count from its window's trade quantities,
/// nested and decided by the data (`fitting::mark_hierarchy`). The count
/// is chosen on prospective evidence: the trades that entered the window
/// after the previous fit scored it (`scored_through_ns`) are scored once
/// by the mark laws each count fits on the quantities before, per channel,
/// against the count in force; their log score differences accumulate
/// across fits (`gains`, each trade at its receipt, aged at the mark law's
/// forgetting rate the online estimator learned) until a count's gain is
/// positive beyond its standard error, which brings that count in force and
/// starts over. The
/// first fit takes the finest bins, its tail at the largest observed
/// quantity: the bound beyond which the kernel's tail is the FIFO-saturated
/// successor.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkBins {
    /// The edges in force (empty before the first fit).
    pub edges: Vec<i64>,
    pub gains: std::collections::BTreeMap<usize, mm_core::control::model::ScoreGain>,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    pub scored_through_ns: Option<u64>,
}

mod mark_partitions;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnlineEvidence {
    seed_cut: CoreWatermark,
    pub(super) updates: u64,
    pub(super) shape_null: Vec<Vec<f64>>,
    pub(super) shape_covariance: Vec<Vec<f64>>,
    pub(super) information: Vec<Vec<f64>>,
    pub(super) online_cross: Arc<Vec<Vec<f64>>>,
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

/// A candidate and its prospective score: the online likelihood of every
/// record accepted since it was fitted.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scored {
    candidate: MarketCandidate,
    frozen: ProspectiveScore,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProspectiveScore {

    filter: OnlineFilter,
    ordinal: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    last_sampled_trade_ns: Option<u64>,
    failure: Option<String>,
}

impl Scored {
    fn interrupt(&mut self) {
        self.frozen.interrupt(&mut self.candidate.parameters);
    }
    fn finish(&mut self) -> Result<()> {
        self.frozen.filter.finish_learning_interval(&mut self.candidate.parameters)
    }
    fn failure(&mut self) -> Option<String> {
        self.frozen.failure.take()
    }
}

impl ProspectiveScore {
    fn interrupt(&mut self, learned: &mut Parameters) {
        if self.failure.is_some() {
            return;
        }
        if let Err(reason) = self.filter.finish_learning_interval(learned)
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
        record: &PublicEvent,
        events: &[(usize, i64)],
        imbalance: f64,

        ordinal: u64,
        watermark: u64,
        learned: &mut Parameters,
    ) {
        if self.failure.is_some() {
            return;
        }
        if self.ordinal != Some(ordinal) {
            self.interrupt(learned);
            if self.failure.is_some() {
                return;
            }
            self.ordinal = Some(ordinal);
        }
        let time = record.end;
        if record.trade.is_some() {
            if !record.batch_trade_time(&mut self.last_sampled_trade_ns) {
                if let Err(reason) = self.filter.finish_learning_interval(learned)
                {
                    self.failure = Some(reason);
                    return;
                }
                self.filter.interrupt();
                self.filter.stats.watermark = self.filter.stats.watermark.max(watermark);
                return;
            }
        }
        if let Err(reason) = self.filter.collect_learning_events(learned, time, events)
        {
            self.failure = Some(reason);
            return;
        }
        // The current batch is still pending. Only completed earlier
        // intervals can change the parameters used to score it.

        if let Err(reason) = self.filter.observe(
            learned,
            time,
            events,
            Some(&[imbalance]),
            watermark,
        ) {
            self.failure = Some(reason);
        }
    }

}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PublicState {
    official_mark: official_mark::Learning,
    /// The public layer of the own-service allocation, learned from the
    /// identified touch services the Official-Mark learner forms.
    public_service: mm_core::joint::service_base::PublicServiceLearner,
    #[serde(skip)]
    forward: mm_core::control::Forward,
    /// Exchange time (ms) of the last identified service, for the status.
    #[serde(skip)]
    last_identified_ms: Option<u64>,
    /// The latest observed record. No Core state is held here: a held
    /// `Arc` would make the writer's next in-place state update copy it.
    #[serde(skip)]
    position: Option<(u64, [u8; 32])>,
    /// Receipt admission state and the current coverage boundary.
    gate: Option<Assembler>,
    /// The warmup window, oldest first, until a law is published: every
    /// accepted record while the host's memory allows, the oldest leaving
    /// for each new one while it does not.
    runs: Runs,
    /// Records the memory bound has evicted from the window.
    window_evicted: u64,
    /// Identifies coverage breaks to the online filters, including after warmup.
    run_serial: u64,
    #[serde(skip)]
    held: usize,
    #[serde(skip)]
    aggressors: [u64; 2],
    collected: u64,
    last_receive_ns: u64,
    /// `collected` when the last fit was started: a fit reads the window, so
    /// the next one waits for a record it did not see.
    fitted_at: u64,
    // Wake on new marked evidence, not on a window's worth of empty frames.
    last_marked_record:u64,
    frontier_trade: [bool; 2],
    frontier_fits: bool,
    repair_trade: [bool; 2],
    // Online scoring cannot change the batch shape subspace. A deficient
    // seed gets a new same-width trial after a fresh batch of observed packets.
    repair_packets: Option<usize>,
    fresh_packets: usize,
    last_packet_end: Option<f64>,
    window_channels:Vec<u64>,
    compacted_records:u64,
    observation_ns: [u64; 4],
    /// The records the window held when the running fit started.
    fit_read: u64,
    #[serde(skip)]
    fit_started: Option<std::time::Instant>,
    #[serde(skip)]
    last_fit: Option<FitTrace>,
    requested_channels: usize,
    incumbent: Option<MarketCandidate>,
    /// The warmup law fixes the observation basis for the prospective score.
    trainer: Option<Scored>,
    /// While a wider law gathers prospective evidence the current law keeps learning.
    expansion: Option<Scored>,
    /// At least one complete covered packet has been scored after adoption.
    qualified: bool,
    // One outstanding job until its result is drained. A reduced memory budget
    // signals cancellation without admitting a second copy of the window.
    adopting: Option<Arc<std::sync::atomic::AtomicBool>>,
    fits_started: u64,
    fits_refused: u64,
    parameter_publications: u64,

    last_refusal: Option<String>,
    last_decision: Option<String>,
    /// The mark bins in force and their accumulated evidence (`MarkBins`),
    /// as the last adopted fit left them.
    mark_bins: MarkBins,
    /// Last learned discount for the next mark-bin comparison. A warmup
    /// fit starts only after its preceding trainer has been retired.
    #[serde(deserialize_with = "Option::deserialize")]
    mark_discount: Option<f64>,
}

#[derive(Serialize)]
struct PublicServiceReport {
    #[serde(flatten)]
    learner: mm_core::joint::service_base::PublicServiceStatus,
    residual_forward:mm_core::control::Forward,
    identified_services_refused: u64,
    /// Lone prints at the resting best whose millisecond had no quote: not
    /// identified (their service unobserved), never counted as zero.
    identified_without_quote: u64,
    /// Exchange time (ms) of the last identified service.
    last_identified_ms: Option<u64>,
}

type Runs = imbl::Vector<Arc<PublicRun>>;

// Count records from the newest one. Keep a predecessor for the first
// exposure, since trimming clears the initial covariates. Eligibility
// after timestamp segmentation is checked before solving.
fn support_span<I: IntoIterator<Item=usize>>(records: impl Iterator<Item=I>, channels: usize) -> Option<usize> {
    let mut seen=vec![false;channels];
    let mut left=channels;
    for (i,marks) in records.enumerate() {
        for j in marks {
            if j<channels && !seen[j] {
                seen[j]=true;
                left-=1;
                if left==0 {return Some(i+2);}
            }
        }
    }
    None
}

#[test]
fn rare_channel_extends_repair_exposure() {
    let rows=[vec![0,0,2],vec![],vec![1]];
    assert_eq!(support_span(rows.iter().cloned(),2),Some(4));
    assert_eq!(support_span(rows.into_iter(),4),None);
}

// Receipt clocks can regress across interruptions, never within a run.
// Both extrema are at run boundaries, even after left truncation.
fn window_span(runs: &Runs) -> u64 {
    let mut first = u64::MAX;
    let mut last = 0;
    for run in runs {
        if let (Some(a), Some(b)) = (run.events.front(), run.events.back()) {
            first = first.min(a.receive_ns);
            last = last.max(b.receive_ns);
        }
    }
    last.saturating_sub(first)
}

/// A warmup fit for the background solver.
pub(super) struct FitJob {
    pub(super) cancelled: Arc<std::sync::atomic::AtomicBool>,
    policy: PublicLearning,
    contract: String,
    instrument: String,
    runs: Runs,
    window_evicted_records: u64,
    cut: CoreWatermark,
    last_run_serial: Option<u64>,
    mark_bins: MarkBins,
    mark_forgetting_per_second: Option<f64>,
    last_tick: usize,
    /// The window's span: from its first record's receipt to its last
    /// before the cut (ns).
    window_ns: u64,
    /// When the fit's search must end (`with_budget`).
    pub(super) deadline: Option<std::time::Instant>,
}

// Record which objective checkpoint first hit the receipt-window budget.
// The paired test executes both fits independently, stopping at the same
// checkpoint so OS scheduling alone cannot make two equal inputs diverge.
#[cfg(test)]
thread_local! {
    static REFERENCE_CUT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}
#[cfg(test)]
pub(super) fn paired_fits(a: FitJob, b: FitJob) -> [Result<Scored>; 2] {
    assert_eq!(a.window_ns, b.window_ns);
    let mut count = 0usize;
    REFERENCE_CUT.set(Some(usize::MAX));
    let first = a.with_budget().run(&mut || count += 1);
    let cut = REFERENCE_CUT.replace(None).unwrap();
    let mut other = 0usize;
    let second = b.run(&mut || {
        other += 1;
        assert!(other <= count, "reference objective paths diverged");
        REFERENCE_CUT.set(Some(cut.saturating_sub(other)));
    });
    REFERENCE_CUT.set(None);
    assert_eq!(count, other);
    [first, second]
}

impl FitJob {
    /// A fit may take at most as long as the window it reads spans: a law
    /// whose fit outlasts its evidence would be older than that evidence.
    pub(super) fn with_budget(mut self) -> Self {
        let budget = std::time::Duration::from_nanos(self.window_ns);
        self.deadline = std::time::Instant::now().checked_add(budget);
        self
    }

    /// `between` runs between objective evaluations: the learning thread
    /// serves a waiting control solve there, and the search resumes from
    /// its own state afterwards.
    pub(super) fn run(self, between: &mut dyn FnMut()) -> Result<Scored> {
        fit(
            &self.policy, &self.contract, &self.instrument, self.runs, self.window_evicted_records,
            self.cut, self.last_run_serial, &self.mark_bins, self.mark_forgetting_per_second, self.last_tick,
            self.deadline, &self.cancelled, between,
        )
    }
}

#[derive(Clone, Serialize)]
struct FitTrace {
    cut: u64,
    window_ns: u64,
    channels: usize,
    records: u64,
    elapsed_ns: Option<u64>,
    completed_at_cut: Option<u64>,
    first_publication_cut: Option<u64>,
    solver: Option<serde_json::Value>,
    rejection: Option<String>,
}

#[derive(Serialize)]
struct Status<'a> {
    official_mark: official_mark::Status<'a>,
    started_at: u64,
    contract: &'a str,
    wal_sequence: Option<u64>,
    wal_chain_sha256: Option<String>,
    collected_records: u64,
    window_records: u64,
    window_evicted_records: u64,
    window_start_seconds: Option<f64>,
    window_end_seconds: Option<f64>,
    window_runs: u64,
    window_breaks: std::collections::BTreeMap<String, u64>,
    window_aggressor_events: [u64; 2],
    window_channel_counts:Vec<(EventKind,u64)>,
    compacted_records:u64,
    missing_inputs: Option<&'a std::collections::BTreeMap<String,u64>>,
    window_starts: u64,
    observation_ns: [u64; 4],
    fit_running: bool,
    fits_started: u64,
    fits_refused: u64,
    parameter_publications: u64,
    last_refusal: &'a Option<String>,
    last_decision: &'a Option<String>,
    candidate_parameters_sha256: Option<&'a str>,
    candidate_has_excitation: Option<bool>,
    trainer_qualified: bool,
    expansion_scoring: bool,
    shape_repair_packets_remaining: Option<usize>,
    trainer_parameters_sha256: Option<&'a str>,
    awaiting_directions: Option<[bool; 2]>,
    trainer_connected: Option<bool>,
    missing_prospective_channels: Option<Vec<EventKind>>,
    trainer_log_likelihood: Option<f64>,
    last_fit: Option<&'a FitTrace>,
    /// The public layer of the own-service allocation: the learner's
    /// counters and the identified services the Official-Mark learner could
    /// not record.
    public_service: PublicServiceReport,
    /// None of this is an order outcome or an economic qualification.
    economic_qualification: &'static str,
}

fn prospective_support(learned: &Parameters, stats: &mm_core::joint::online::OnlineStats) -> bool {
    learned.connected_ladder() && learned.imbalance_memory.rate().is_ok()
        && stats.estimator.updates > 0 && stats.unsupported_events == 0
        && learned.scored_ladder(stats.channels.iter().map(|c|c.events))
        && stats.exposure_seconds > 0. && stats.log_likelihood().is_finite()
}

fn fisher_bytes(last_tick: usize) -> usize {
    let n = last_tick.saturating_add(1).saturating_mul(6);
    let dimension = n.saturating_add(1).saturating_pow(2).saturating_mul(2);
    dimension.saturating_pow(2).saturating_mul(size_of::<f64>())
}

// The neighbour is observed immediately, but the first model must earn
// its support on the touch before spending information on deeper rows.
fn fit_levels(qualified: bool, width: usize, wider: bool) -> usize {
    if qualified { width + usize::from(wider) } else { 1 }
}

#[test]
fn identify_touch_before_growing() {
    assert_eq!(fit_levels(false, 1, true), 1);
    assert_eq!(fit_levels(true, 1, false), 1);
    assert_eq!(fit_levels(true, 1, true), 2);
}

fn deficient_shape(rows: &[Vec<f64>]) -> bool {
    let Some(row) = rows.first() else { return false };
    let resolution = rows.len().max(row.len()) as f64 * f64::EPSILON;
    rows.iter().flatten().map(|v|v*v).sum::<f64>() > resolution.powi(2)
}

#[test]
fn shape_repair_ignores_only_roundoff() {
    assert!(!deficient_shape(&[]));
    assert!(!deficient_shape(&[vec![f64::EPSILON,0.]]));
    assert!(deficient_shape(&[vec![0.,1.]]));
}

impl PublicState {
    fn cancel_work(&mut self) {
        if let Some(flag) = &self.adopting {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    fn fit_cancelled(&self) -> bool {
        self.adopting.as_ref().is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
    }

    fn drain_cancelled(&mut self) -> bool {
        if !self.fit_cancelled() { return false; }
        self.adopting = None;
        // The obsolete fit's window and backoff do not describe this scale.
        self.fit_read = 0;
        self.fitted_at = 0;
        self.fits_refused = self.fits_refused.saturating_add(1);
        true
    }

    fn refuse_fit(&mut self, reason: String) {
        self.adopting = None;
        self.fits_refused = self.fits_refused.saturating_add(1);
        if let Some(trace) = &mut self.last_fit { trace.rejection = Some(reason.clone()); }
        self.last_refusal = Some(reason);
    }

    // A rejected wider fit has no authority over the incumbent's evidence.
    fn check_scores(&mut self) -> Result<()> {
        if let Some(reason) = self.trainer.as_mut().and_then(Scored::failure) {
            return self.refute_trial(false, reason);
        }
        if let Some(reason) = self.expansion.as_mut().and_then(Scored::failure) {
            self.refute_trial(true, reason)?;
        }
        Ok(())
    }

    fn interrupt_scores(&mut self) -> Result<()> {
        if self.adopting.is_some() && !self.qualified {
            return Ok(());
        }
        for trainer in self.trainer.iter_mut().chain(&mut self.expansion) {
            trainer.interrupt();
        }
        self.check_scores()
    }

    /// Takes one committed public batch through the gates, and what they
    /// accept into the window and the scores.
    fn consume(
        &mut self,
        spec: &crate::learning_window::Spec,
        batch: &LearningReceipt<'_>,
        core_trade_clock_rejected: bool,
    ) -> Result<()> {
        let state = batch.applied_state;
        if self.gate.is_none() {
            self.gate = Some(Assembler::new(spec.clone())?);
        }
        let last_tick = self.last_tick();
        let gate = self.gate.as_mut().ok_or("public gate was not opened")?;
        let receive_ns = batch.frame.receive_ns;
        if receive_ns < self.last_receive_ns {
            gate.end("receive_clock_regressed");
            self.official_mark.interrupt_trades();
        }
        // The score uses only installed channels. The batch window also
        // observes the next physical tick, independent of the imbalance rank.
        self.frontier_fits = fisher_bytes(last_tick) <= state.calibration_index_budget_bytes() as usize;
        let windowing = self.frontier_fits || (self.repair_packets.is_some() && fisher_bytes(last_tick-1) <= state.calibration_index_budget_bytes() as usize)
            || !self.qualified;
        if gate.source_changed(batch) {
            gate.end("source_epoch_changed");
            self.official_mark.interrupt_trades();
        }
        let start = std::time::Instant::now();
        let (piece, price_only) = gate.push_public(state, batch, core_trade_clock_rejected, last_tick)?;
        self.observation_ns[0] += start.elapsed().as_nanos() as u64;
        let coverage_open = piece.is_some();
        if !windowing && self.held != 0 {
            self.clear_window();
        }
        if let Some(piece) = piece {
            if !piece.continues || self.run_serial == 0 {
                self.official_mark.interrupt(batch.record_sequence, "public conditioning run changed");
                self.run_serial += 1;
                if windowing {
                    // A run that never held a record leaves nothing behind.
                    if self.runs.back().is_some_and(|run| run.events.is_empty()) {
                        self.runs.pop_back();
                    }
                    self.runs.push_back(Arc::new(PublicRun {
                        start: piece.start,
                        start_covariates: None,
                        start_sampled_trade_ns: None,
                        events: Default::default(),
                    }));
                }
            }
            // A qualified trainer released its window. Loss of support
            // can restart collection inside a still continuous market run.
            // The first new receipt is the left boundary, never exposure
            // from the discarded prefix.
            if windowing && self.runs.is_empty() {
                self.runs.push_back(Arc::new(PublicRun {
                    start: piece.event.end,
                    start_covariates: None,
                    start_sampled_trade_ns: None,
                    events: Default::default(),
                }));
            }
            let event = &piece.event;
            self.collected = self.collected.saturating_add(1);
            for trainer in self.trainer.iter_mut().chain(&mut self.expansion) {
                let packet: Vec<_> = event.marks.iter().filter_map(|&(kind, lots)|
                    trainer.candidate.parameters.channel_index(kind).map(|channel| (channel, lots))).collect();
                let start = std::time::Instant::now();
                trainer.frozen.observe(event, &packet, event.covariates[0],
                    self.run_serial, batch.record_sequence, &mut trainer.candidate.parameters);
                self.observation_ns[1] += start.elapsed().as_nanos() as u64;
            }
            self.check_scores()?;
            let mut event = piece.event;
            if windowing {
                // A failed or repeatedly rejected fit must not grow
                // its next input indefinitely. Retain the rolling suffix,
                // including the correct covariate at its left boundary.
                let bound = self.window_limit(state);
                if bound == 0 {
                    self.window_evicted = self.window_evicted.saturating_add(self.held as u64).saturating_add(1);
                    self.clear_window();
                } else {
                    // The compensator on a constant-feature silent interval is
                    // additive. Keep the origin and terminal cut, including the
                    // timestamp gcd; never collapse a packet or a gap boundary.
                    if let Some(run)=self.runs.back_mut() {
                        let events=&mut Arc::make_mut(run).events;
                        if let Some(prev)=events.back()
                            && prev.trade.is_none() && prev.marks.is_empty()
                            && prev.end<event.end
                            && let Some(left)=events.len().checked_sub(2).and_then(|j|events.get(j))
                            && left.end<prev.end && left.covariates==prev.covariates
                            && left.trade.is_none()
                        {
                            event.clock_divisor=crate::learning_window::receipt_gcd(prev.clock_divisor,event.clock_divisor);
                            events.pop_back();
                            self.held-=1;
                            self.compacted_records=self.compacted_records.saturating_add(1);
                        }
                    }
                    // Evict before appending to keep the live suffix bounded.
                    self.evict_beyond(bound - 1);
                    let run = self
                        .runs
                        .back_mut()
                        .ok_or("public window has no open run")?;
                    self.held += 1;
                    if !event.marks.is_empty(){
                        self.last_marked_record=self.collected;
                        if self.repair_packets.is_some() && self.last_packet_end != Some(event.end)
                            && event.marks.iter().any(|(k,_)| k.ladder_index().is_some_and(|j|j/6<last_tick)) {
                            self.fresh_packets = self.fresh_packets.saturating_add(1);
                            self.last_packet_end = Some(event.end);
                        }
                        self.window_channels.resize((last_tick+1)*6,0);
                        for &(kind,_) in &event.marks{
                            if let Some(j)=kind.ladder_index(){
                                self.window_channels[j]+=1;
                                if let Some(side) = kind.trade_direction() {
                                    if j / 6 == last_tick {
                                        self.frontier_trade[side] = true;
                                    } else {
                                        self.repair_trade[side] = true;
                                    }
                                }
                            }
                        }
                    }
                    for (count, observed) in self.aggressors.iter_mut().zip(event.aggressor_counts()) {
                        *count += observed;
                    }
                    Arc::make_mut(run).events.push_back(Arc::new(event));
                }
            }
        }
        let start = std::time::Instant::now();
        if !coverage_open {
            self.interrupt_scores()?;
            self.official_mark.interrupt(batch.record_sequence, "public conditioning coverage closed");
            if !price_only {
                self.official_mark.interrupt_trades_for_receipt(batch);
            }
        }
        // The trade stream's own learned forgetting rate (1/s), when an
        // online estimator of it is running.
        let forgetting_rate = self.trainer.as_ref().map(|seed| seed.frozen.filter.stats.estimator.forgetting.rate);
        self.public_service.set_event_limit(self.window_limit(state));
        if coverage_open || price_only {
            let decay=self.public_service.decay_at(receive_ns);
            self.official_mark.observe_trades(batch, forgetting_rate, price_only, decay);
        }
        // Every batch hands the identification stream over in node order:
        // the identified services, the moves of the resting best that end a
        // stay, and the breaks (any dropped trades, a closed coverage, a
        // refused record) that drop the open blocks.
        let lot = state.config.contract.units().lot;
        for event in self.official_mark.drain_identified_events() {
            match event {
                official_mark::IdentifiedEvent::Service(service) => {
                    self.last_identified_ms = Some(service.transaction_ms);
                    let observation = mm_core::joint::service_base::ServiceObservation::from_touch(
                        service.receive_ns, service.resting_side, service.price_ticks, service.distance_ticks, service.ordinary_lots,
                        service.touch_before_atoms, service.touch_after_atoms, lot,
                    )?;
                    if let Some(observation) = observation {
                        self.public_service.observe(observation)?;
                    }
                }
                official_mark::IdentifiedEvent::BestMoved {ms,best,shown,stamp} => {
                    let depth = shown.filter(|x|lot>0 && x.iter().all(|v|*v>0 && *v%lot==0))
                        .map(|x|x.map(|v|v/lot));
                    if let Some(shown)=depth {
                        use mm_core::control::model::{Change, Book};
                        self.public_service.record(ms,stamp.received,stamp.sequence,f64::from_bits(stamp.decay_bits),Change::Book(Book{best,shown}))?;
                    } else {self.public_service.break_path();self.forward.interrupt();}
                }
                official_mark::IdentifiedEvent::Print {ms,side,price,lots,stamp} =>
                    self.public_service.record(ms,stamp.received,stamp.sequence,f64::from_bits(stamp.decay_bits),
                        mm_core::control::model::Change::Print{side,price,lots})?,
                official_mark::IdentifiedEvent::IncompletePath => {self.public_service.break_path();self.forward.interrupt();}
                official_mark::IdentifiedEvent::Break => {self.public_service.interrupt();self.forward.interrupt();}
            }
        }
        if let Some(frontier)=self.official_mark.service_frontier() {self.public_service.seal(frontier);}
        if batch.frame.facts.iter().any(|fact| matches!(fact, mm_core::input::Fact::OfficialMark(_))) {
            let mark_coordinates = if coverage_open {
                official_mark::coordinates(state, receive_ns)
            } else {
                Err("Official-Mark public conditioning coverage is closed".into())
            };
            self.official_mark.consume(batch, mark_coordinates, forgetting_rate)?;
        } else if coverage_open {
            self.official_mark.expire_preceding_receipt(
                batch.record_sequence, receive_ns, mm_core::facts::MARK_CONTINUITY_NS,
            );
        }
        self.last_receive_ns = receive_ns;
        self.observation_ns[2] += start.elapsed().as_nanos() as u64;
        Ok(())
    }

    fn clear_window(&mut self) {
        self.runs = Default::default();
        self.held = 0;
        self.window_channels.clear();
        self.frontier_trade = [false; 2];
        self.repair_trade = [false; 2];
        self.fresh_packets = 0;
        self.last_packet_end = None;
        self.aggressors = [0; 2];
    }

    fn last_tick(&self) -> usize {
        // Start measuring the neighbour with touch. A wider frontier
        // starts a fresh window so its unmeasured past is never silence.
        self.incumbent.as_ref().map_or(1, |c| c.parameters.channels.len() / 6)
    }

    fn window_limit(&self, state: &State) -> usize {
        // Charge one run per event even if continuous. Count both Arc
        // headers and handles along with the two owned payloads.
        let event = size_of::<PublicEvent>() + size_of::<Arc<PublicEvent>>();
        let run = size_of::<PublicRun>() + size_of::<Arc<PublicRun>>();
        let marks = self.last_tick().saturating_add(1)
            .saturating_mul(4 * size_of::<(EventKind, i64)>());
        state.calibration_index_budget_bytes() as usize / marks.saturating_add(event + run + 4 * size_of::<usize>()
            // Ring + published tape, cut and the two publication indices.
            + 2 * size_of::<mm_core::control::model::ServiceEvent>()
            + size_of::<mm_core::control::model::Cut>() + 2 * size_of::<usize>())
    }

    fn reduce_budget(&mut self, state: &State) {
        let bound = self.window_limit(state);
        if bound == 0 {
            self.window_evicted = self.window_evicted.saturating_add(self.held as u64);
            self.clear_window();
        } else {
            self.evict_beyond(bound);
        }
        if self.adopting.is_some() && self.fit_read > bound as u64 {
            self.last_refusal = Some("public fit window exceeds reduced observation budget".into());
            self.cancel_work();
            return;
        }

    }

    /// The oldest window records leave until `bound` remain. What remains of
    /// their run begins where the last one that left ended, as a sequence
    /// observed from there.
    fn evict_beyond(&mut self, bound: usize) {
        while self.held > bound {
            let Some(oldest) = self.runs.front_mut() else {
                break;
            };
            let oldest = Arc::make_mut(oldest);
            match oldest.events.pop_front() {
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
                    for &(kind,_) in &event.marks{
                        if let Some(j)=kind.ladder_index(){self.window_channels[j]-=1;}
                    }
                    self.window_evicted = self.window_evicted.saturating_add(1);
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
    }
    /// One committed record, in WAL order, with the states around it.
    pub(super) fn observe(
        &mut self,
        spec: &crate::learning_window::Spec,
        sequence: u64,
        before: &Arc<State>,
        event: &Event,
        after: &Arc<State>,
    ) -> Result<()> {
        if after.calibration_index_budget_bytes() < before.calibration_index_budget_bytes() {
            self.reduce_budget(after);
        }
        let coverage_break = match event {
            Event::BookInvalid { .. } => Some("canonical_book_invalid"),
            Event::ClockDiscontinuity { .. } => Some("canonical_clock_discontinuity"),
            _ => None,
        };
        if let Some(reason) = coverage_break {
            self.official_mark.interrupt(sequence, reason);
            self.official_mark.interrupt_trades();
            if let Some(gate) = &mut self.gate {
                gate.end(reason);
            }
            return self.interrupt_scores();
        }
        if let Event::EvidenceApplied { frame, applied_ns, .. } = event
            && before.source_sequences.get(&frame.source) != after.source_sequences.get(&frame.source)
            && let Some(batch) = LearningReceipt::from_history(before, frame, *applied_ns, after, sequence)?
        {
            // Only a later public receipt closes the preceding packet.
            // A host pass can end between two equal-time marks. Selecting
            // a law there would irrevocably qualify or refute a partial
            // packet and could change the prediction of its own next mark.
            // Keep the previous WAL cut until selection is complete.
            if batch.training_exclusion.is_none() && batch.causal_gap.is_none()
                && frame.receive_ns > self.last_receive_ns
                && let Some(seed) = &mut self.trainer
                && let Ok(next) = mm_core::control::model::model_time(spec.time_origin_ns, frame.receive_ns)
                && seed.frozen.filter.stats.memory.as_ref().is_none_or(|memory| next > memory.time)
            {
                // Close the packet before evaluating a publication.
                let close = std::time::Instant::now();
                if let Err(reason) = seed.finish() {
                    self.refute_trial(false,reason)?;
                }
                let trial_closed = if let Some(trial) = &mut self.expansion
                    && trial.frozen.filter.stats.memory.as_ref().is_none_or(|m| next > m.time)
                {
                    match trial.finish() {
                        Ok(()) => true,
                        Err(reason) => {
                            self.refute_trial(true, reason)?;
                            false
                        }
                    }
                } else { false };
                self.observation_ns[1] += close.elapsed().as_nanos() as u64;
                let publication = std::time::Instant::now();
                // Publish at most one revision per closed packet. The wider
                // law takes ownership only when it can actually publish.
                let replaced = if trial_closed {
                    match self.publish(true) {
                        Ok(result) => result,
                        Err(reason) => { self.refute_trial(true,reason)?; false }
                    }
                } else { false };
                if !replaced && let Err(reason) = self.publish(false) {
                    self.refute_trial(false,reason)?;
                }
                self.observation_ns[3] += publication.elapsed().as_nanos() as u64;
            }
            self.consume(
                spec,
                &batch,
                !frame.batch_trade_time_qualified(before.last_public_trade.as_ref()),
            )?;
        }
        Ok(())
    }

    pub(super) fn position(&self) -> Option<&(u64, [u8; 32])> {
        self.position.as_ref()
    }

    pub(super) fn incumbent(&self) -> Option<&MarketCandidate> {
        self.incumbent.as_ref()
    }

    /// Review time of the public law: the most recent *scored* public
    /// observation plus the discounted exposure ∫exp(−k·age) over the
    /// observed span. It is an amount-of-evidence proxy that says when the
    /// law must be re-read, not a proven period over which its forecast
    /// holds; it is not the release applicability H nor any solve budget
    /// (`QuotePublisher`). A fresh WAL/account cut cannot roll it.
    pub(super) fn review_at_ns(&self, now_ns: u64) -> Option<u64> {
        let candidate = self.incumbent()?;
        let (at, span) = match &self.trainer {
            Some(seed) => {
                let selected = &seed.frozen;
                let stats=&selected.filter.stats;
                if selected.failure.is_some() || stats.unsupported_events > 0 ||
                    !stats.log_likelihood().is_finite() { return None; }
                if selected.ordinal.is_none() { return None; }
                if !(stats.exposure_seconds.is_finite() && stats.exposure_seconds > 0.0) { return None; }
                // Reopening a run sets the memory clock but scores no
                // interval. It cannot roll a pre-gap review into the future.
                if stats.at_initial_boundary { return None; }
                let observed = stats.time.filter(|time| time.is_finite() && *time >= 0.0)?;
                let at = candidate.time_origin_ns.checked_add((observed * 1e9).round() as u64)?;
                // Only accepted, closed intervals support renewal. The
                // current packet and rejected steps are still in the score.
                let span = selected.filter.completed_learning_exposure()?;
                let rate = stats.estimator.forgetting.rate;
                let effective = if rate > 0.0 { -(-rate * span).exp_m1() / rate } else { span };
                (at, effective)
            }
            None => return None,
        };
        // An overdue review asks the worker to read the evidence now. It
        // cannot invalidate a scored fit, or allow an account-only update
        // to manufacture a later review date.
        if at > now_ns || !span.is_finite() || span <= 0.0 {
            return None;
        }
        at.checked_add((span * 1e9) as u64).filter(|&review| review > candidate.time_origin_ns)
    }

    /// The published public layer of the own-service allocation.
    pub(super) fn public_service_law(&mut self,state:&State,latest:Option<&mm_core::control::model::Model>) -> mm_core::control::model::PublicServiceLaw {
        let mut law=self.public_service.law();
        let contract=&state.config.contract;
        let origin=self.official_mark.probe_origin(contract.units().lot);
        let budget=state.market_applicable_until_ns(state.clock_ns).saturating_sub(state.clock_ns)/2;
        self.forward.publish(Arc::make_mut(&mut law.paths),origin,state.model.as_deref().or(latest),contract,budget);
        law
    }

    pub(super) fn official_mark(&self) -> &official_mark::Learning {
        &self.official_mark
    }

    pub(super) fn study_fit(&self) -> serde_json::Value {
        serde_json::json!({
            "fit": self.last_fit,
            "seed_cut":self.trainer.as_ref().map(|s|s.candidate.trained_through.sequence),
        })
    }

    pub(super) fn fit_running(&self) -> bool {
        self.adopting.is_some()
    }

    /// The warmup fit, when no fitted law is on trial or qualified, none is
    /// running, and the window holds a record the last fit did not read.
    pub(super) fn start_fit(
        &mut self, policy: &PublicLearning, contract: &str, instrument: &str, next_ns: u64,
    ) -> Option<FitJob> {
        // Both aggressors must have observed marks. The fit checks each fitted channel.
        let [buys, sells] = self.aggressors;
        // Continue scoring the installed basis during a wider batch fit.
        let width = self.last_tick();
        let supported = self.window_channels.chunks_exact(6)
            .take_while(|row| !row.contains(&0)).count();
        let wider = self.qualified && self.repair_packets.is_none() && self.frontier_trade == [true;2] && supported > width && self.frontier_fits;
        let repairing = !wider && self.repair_trade == [true;2] && supported >= width
            && self.repair_packets.is_some_and(|n| self.fresh_packets >= n);
        let expanding = self.qualified && (wider || repairing);
        if (!expanding && (self.qualified || self.trainer.is_some()))
            || self.adopting.is_some()
            || self.expansion.is_some()
            || self.collected == self.fitted_at
            || self.last_marked_record <= self.fitted_at
            || self.window_channels.len()<6 || self.window_channels[..6].contains(&0)
            || buys == 0
            || sells == 0
        {
            return None;
        }
        if next_ns <= self.last_receive_ns { return None; }
        let next = mm_core::control::model::model_time(policy.time_origin_ns, next_ns).ok()?;
        let last = self.runs.iter().rev().find_map(|run| run.events.back())?;
        if next <= last.end { return None; }
        let (sequence, hash) = self.position?;
        let target = fit_levels(self.qualified, width, wider);
        // Preserve the previous measured span and support for every requested row.
        // Trim the fit snapshot only. Rare frontier trades stay observable.
        let mut runs = self.runs.clone();
        let mut read = self.held;
        if repairing && self.fit_read > 0 {
            let span=support_span(runs.iter().rev().flat_map(|r|r.events.iter().rev())
                .map(|event|event.marks.iter().filter_map(|(kind,_)|kind.ladder_index())),target*6)?;
            // Allow new evidence into a deficient batch, within the existing
            // memory bound. A fixed-length suffix can repeat the same rank
            // deficit indefinitely even after many fresh packets.
            read = read.min(span.max((self.fit_read as usize).saturating_add(self.fit_read as usize)));
            let mut skip = self.held-read;
            while skip != 0 {
                let head = runs.front()?;
                if head.events.len() <= skip {
                    skip -= head.events.len();
                    runs.pop_front();
                } else {
                    let head = Arc::make_mut(runs.front_mut()?);
                    for _ in 0..skip {
                        let event = head.events.pop_front()?;
                        head.start = event.end;
                        head.start_covariates = None;
                        if event.trade.is_some() {
                            event.batch_trade_time(&mut head.start_sampled_trade_ns);
                        }
                    }
                    skip = 0;
                }
            }
        }
        let last_run_serial = self
            .runs
            .back()
            .filter(|run| {
                !run.events.is_empty() && self.gate.as_ref().is_some_and(Assembler::has_open_run)
            })
            .map(|_| self.run_serial);
        let cut = CoreWatermark { sequence, chain_hash: mm_core::journal::hex(&hash) };
        let window_ns = window_span(&runs);
        // The window the fit reads: the next fit waits for a later record.
        // Refit the wider event ladder only after fresh trade evidence on
        // both sides of that frontier. Repeated depth deltas are not trades.
        if wider { self.frontier_trade = [false;2]; }
        self.repair_trade = [false;2];
        self.fresh_packets = 0;
        self.fitted_at = self.collected;
        self.fit_read = read as u64;
        self.requested_channels = target*6;
        self.fit_started = Some(std::time::Instant::now());
        self.last_fit = Some(FitTrace {
            cut: sequence, window_ns, channels: self.requested_channels, records: self.fit_read,
            elapsed_ns: None, completed_at_cut: None, first_publication_cut: None,
            solver: None, rejection: None,
        });
        self.fits_started += 1;
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.adopting = Some(Arc::clone(&cancelled));
        Some(FitJob {
            cancelled,
            policy: policy.clone(),
            contract: contract.into(),
            instrument: instrument.into(),
            runs,
            window_evicted_records: self.window_evicted + (self.held-read) as u64,
            cut,
            last_run_serial,
            mark_bins: self.mark_bins.clone(),
            // The mark law's forgetting rate the online estimator learned,
            // the rate the bins' evidence ages at (0 before one exists).
            mark_forgetting_per_second: match &self.trainer {
                Some(seed) => Some(seed.frozen.filter.stats.estimator.forgetting.rate),
                None => self.mark_discount,
            },
            last_tick: target-1,
            window_ns,
            deadline: None,
        })
    }

    pub(super) fn adopt(&mut self, outcome: Result<Scored>) {
        if let Some(trace) = &mut self.last_fit {
            trace.elapsed_ns = self.fit_started.take().map(|start|start.elapsed().as_nanos() as u64);
            trace.completed_at_cut = self.position.as_ref().map(|p|p.0);
            match &outcome {
                Err(reason) => trace.rejection = Some(reason.clone()),
                Ok(seed) => if let CandidateEvidence::Warmup(e) = &seed.candidate.evidence {
                    trace.solver = Some(serde_json::json!({
                        "dimension":e.dimension, "fisher_rank":e.fisher_rank, "backtracks":e.backtracks,
                        "evaluations":e.fit_evaluations, "cpu_ns":e.fit_cpu_ns,
                        "termination":e.fit_termination, "packets":e.train_packets,
                        "shape_null_rows":e.shape_null.len(), "note":e.note
                    }));
                }
            }
        }
        if self.drain_cancelled() { return; }
        if self.adopting.take().is_none() {
            self.refuse_fit("public fit result lacks its adoption state".into());
            return;
        }
        let mut trainer = match outcome {
            Ok(t) => t,
            Err(reason) => { self.refuse_fit(reason); return; }
        };
        let learned = &trainer.candidate.parameters;
        if self.qualified {
            let CandidateEvidence::Warmup(e) = &trainer.candidate.evidence else {
                self.refuse_fit("replacement lacks batch evidence".into());
                return;
            };
            let expected = self.requested_channels;
            // A new basis must be installed before its controller can be
            // built. Reject unidentifiable replacements here, never wait
            // for a control bound to a not-yet-installed basis.
            if deficient_shape(&e.shape_null) {
                if self.repair_packets.is_some() {
                    self.repair_packets = Some(e.train_packets);
                }
                self.refuse_fit("replacement fit has unidentified shape; retaining incumbent".into());
                return;
            }
            if self.repair_packets.is_some() {
                self.repair_packets=Some(e.train_packets);
            }
            if learned.channels.len() != expected {
                self.refuse_fit(format!("replacement width {} != {expected}",learned.channels.len()));
                return;
            }
        }
        // Start prospective scoring at adoption, across no unobserved interval.
        trainer.frozen.filter.freeze_parameters();
        trainer.interrupt();
        if let Some(reason) = trainer.failure() {
            self.refuse_fit(reason);
            return;
        }
        self.last_decision = Some(format!(
            "fitted joint seed {} through record {}; awaiting prospective evidence",
            trainer.candidate.parameters_sha256, trainer.candidate.trained_through.sequence
        ));
        if self.qualified {
            self.expansion = Some(trainer);
        } else {
            self.trainer = Some(trainer);
        }
        self.last_refusal = None;
    }

    /// Predictable marked Hawkes likelihood through the last closed packet.
    fn prospective_evidence(stats: &mm_core::joint::online::OnlineStats, cut: &CoreWatermark) -> Result<Option<ProspectiveEvidence>> {
        let events = stats.channels.iter().try_fold(0u64, |n, channel| n.checked_add(channel.events))
            .ok_or("Hawkes prospective event count overflow")?;
        let log_likelihood = stats.log_likelihood();
        if !stats.exposure_seconds.is_finite() || !log_likelihood.is_finite() {
            return Err("nonfinite prospective Hawkes evidence".into());
        }
        if events == 0 || stats.exposure_seconds <= 0.0 {
            return Ok(None);
        }
        Ok(Some(ProspectiveEvidence {
            channel_events: stats.channels.iter().map(|c| c.events).collect(),
            scored_through: cut.clone(),
            events,
            exposure_seconds: stats.exposure_seconds,
            log_likelihood,
        }))
    }

    fn publish(&mut self, expanding: bool) -> Result<bool> {
        let trial = if expanding { &self.expansion } else { &self.trainer };
        let (Some(seed), Some((sequence, hash))) = (trial, &self.position) else {
            return Ok(false);
        };
        let filter = &seed.frozen.filter;
        let learned = &seed.candidate.parameters;
        if filter.stats.unsupported_events != 0 {
            return self.refute_trial(expanding, "lost frozen prospective support".into()).map(|()| false);
        }
        if !learned.has_excitation() {
            return self.refute_trial(expanding, "online fit lost all Hawkes excitation".into()).map(|()| false);
        }
        let stats = &filter.stats;
        if !stats.batch_marks.iter().zip(&learned.channels)
            .any(|(marks,c)| !marks.is_empty() && c.kind.trade_direction().is_some()) {
            return Ok(false);
        }
        let Some(exposure_seconds) = filter.completed_learning_exposure() else { return Ok(false) };
        let estimator = &stats.estimator;
        if !expanding && self.qualified && self.incumbent.as_ref().is_some_and(|law|
            matches!(&law.evidence, CandidateEvidence::Online(e) if e.updates == estimator.updates)) {
            return Ok(false);
        }
        if !prospective_support(learned, stats) { return Ok(false); }
        let cut = CoreWatermark { sequence: *sequence, chain_hash: mm_core::journal::hex(hash) };
        let prospective = Self::prospective_evidence(stats, &cut)?;
        if prospective.is_none() { return Ok(false); }
        let identity = seed.candidate.parameters_sha256.clone();
        learned.validate(0.0, 10000)?;
        let candidate = MarketCandidate {
            version: CANDIDATE_VERSION,
            instrument: seed.candidate.instrument.clone(),
            learner_contract: seed.candidate.learner_contract.clone(),
            time_origin_ns: seed.candidate.time_origin_ns,
            parameters: learned.clone(),
            parameters_sha256: identity,
            trained_through: cut,
            evidence: CandidateEvidence::Online(OnlineEvidence {
                seed_cut: seed.candidate.trained_through.clone(),
                updates: estimator.updates,
                shape_covariance: match &seed.candidate.evidence {
                    CandidateEvidence::Warmup(e)=>e.shape_covariance.clone(),
                    CandidateEvidence::Online(e)=>e.shape_covariance.clone(),
                },
                shape_null: match &seed.candidate.evidence {
                    CandidateEvidence::Warmup(e)=>e.shape_null.clone(),
                    CandidateEvidence::Online(e)=>e.shape_null.clone(),
                },
                information: estimator.information_factors.clone(),
                online_cross: Arc::new(estimator.online_cross.clone()),
                exposure_seconds,
            }),
            prospective,
        };
        if let Some(trace) = &mut self.last_fit
            && trace.cut == seed.candidate.trained_through.sequence
        {
            trace.first_publication_cut.get_or_insert(*sequence);
        }
        self.last_decision = Some(format!(
            "published frozen law {} through scored trade cut {sequence}",
            candidate.parameters_sha256,
        ));
        if expanding || !self.qualified {
            let previous_tick = self.last_tick();
            if let CandidateEvidence::Warmup(warmup) = &seed.candidate.evidence {
                self.mark_bins = warmup.mark_bins.clone();
                self.repair_packets = deficient_shape(&warmup.shape_null).then_some(warmup.train_packets);
            }
            if expanding { self.trainer = self.expansion.take(); }
            self.qualified = true;
            // The asynchronous fit read a prefix. Retain the bounded window
            // and packets collected since the cut when coverage is unchanged.
            if candidate.parameters.channels.len() / 6 != previous_tick {
                self.clear_window();
            }
        }
        self.incumbent = Some(candidate);
        self.parameter_publications += 1;
        Ok(true)
    }

    /// Retire only the failed learner candidate. A new fit must include
    /// later observations. No synthetic model or publication is counted.
    fn refute_trial(&mut self, expanding: bool, reason: String) -> Result<()> {
        self.expansion = None;
        if expanding {
            self.fits_refused += 1;
            self.last_refusal = Some(reason);
            return Ok(());
        }
        let seed = self.trainer.take().ok_or("public trial without a trainer")?;
        self.mark_discount = Some(seed.frozen.filter.stats.estimator.forgetting.rate);
        if self.qualified {
            let previous_tick = self.last_tick();
            self.incumbent = None;
            if previous_tick != self.last_tick() {
                self.clear_window();
            }
        }
        self.qualified = false;
        self.repair_packets = None;
        self.last_decision = Some(reason.clone());
        self.fits_refused += 1;
        self.last_refusal = Some(reason);
        Ok(())
    }

    /// The last record wholly observed: the cut that fits and publications
    /// name. Inside a run of quotes it is still the record before the run.
    pub(super) fn reached(&mut self, cut: (u64, [u8; 32])) {
        self.position = Some(cut);
    }

    /// The operator status, encoded on the event thread; the background
    /// thread writes it.
    pub(super) fn status(&self, contract: &str, started_at: u64) -> Result<Vec<u8>> {
        let fit_running = self.fit_running();
        let trainer_log_likelihood = self.trainer.as_ref().and_then(|trainer| {
            let stats = &trainer.frozen.filter.stats;
            let value = stats.log_likelihood();
            (stats.exposure_seconds > 0. && stats.unsupported_events == 0 && value.is_finite()).then_some(value)
        });
        let window = self.runs.iter().filter(|run| !run.events.is_empty());
        let window_start_seconds = window.clone().next().map(|run| run.start);
        let window_end_seconds = window.last().and_then(|run| run.events.back()).map(|event| event.end);
        // The most frequent reasons only, so the status stays bounded.
        let mut breaks: Vec<(String, u64)> = self
            .gate
            .iter()
            .flat_map(|gate| gate.breaks().iter().map(|(reason, n)| (reason.clone(), *n)))
            .collect();
        breaks.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        breaks.truncate(16);
        super::learner::encode_status(
            &Status {
                official_mark: self.official_mark.status(),
                started_at,
                contract,
                wal_sequence: self.position.as_ref().map(|p| p.0),
                wal_chain_sha256: self.position.as_ref().map(|p| mm_core::journal::hex(&p.1)),
                collected_records: self.collected,
                window_records: self.held as u64,
                window_evicted_records: self.window_evicted,
                window_start_seconds,
                window_end_seconds,
                window_runs: self.runs.len() as u64,
                window_breaks: breaks.into_iter().collect(),
                window_aggressor_events: self.aggressors,
                compacted_records:self.compacted_records,
                window_starts:self.run_serial,
                missing_inputs:self.gate.as_ref().map(|g| &g.missing_inputs),
                observation_ns:self.observation_ns,
                window_channel_counts:EventKind::ladder(self.last_tick()).zip(self.window_channels.iter().copied()).collect(),
                fit_running,
                fits_started: self.fits_started,
                fits_refused: self.fits_refused,
                parameter_publications: self.parameter_publications,
                missing_prospective_channels: self.trainer.as_ref().map(|seed| {
                    let learned = &seed.candidate.parameters;
                    learned.channels.iter().enumerate().filter_map(|(i, c)| {
                        (!seed.frozen.filter.stats.channels.get(i).is_some_and(|v| v.events > 0)).then_some(c.kind)
                    }).collect()
                }),
                trainer_connected: self.trainer.as_ref().map(|seed| seed.candidate.parameters.connected_ladder()),
                awaiting_directions: self.trainer.as_ref().map(|seed| {
                    let learned = &seed.candidate.parameters;
                    let mut missing = [true; 2];
                    for (ch, score) in learned.channels.iter().zip(&seed.frozen.filter.stats.channels) {
                        if score.events > 0 && let Some(i) = ch.kind.trade_direction() { missing[i] = false; }
                    }
                    missing
                }),
                last_refusal: &self.last_refusal,
                last_decision: &self.last_decision,
                candidate_parameters_sha256: self.incumbent().map(|c| c.parameters_sha256.as_str()),
                candidate_has_excitation: self.incumbent().map(|law|
                    law.parameters.has_excitation()),
                trainer_qualified: self.qualified,
                expansion_scoring: self.expansion.is_some(),
                shape_repair_packets_remaining: self.repair_packets.map(|n|n.saturating_sub(self.fresh_packets)),
                trainer_parameters_sha256: self.trainer.as_ref()
                    .map(|trainer| trainer.candidate.parameters_sha256.as_str()),
                trainer_log_likelihood,
                last_fit:self.last_fit.as_ref(),
                public_service: PublicServiceReport {
                    learner: self.public_service.status(),
                    residual_forward:self.forward.clone(),
                    identified_services_refused: self.official_mark.identified_services_refused(),
                    identified_without_quote: self.official_mark.identified_without_quote(),
                    last_identified_ms: self.last_identified_ms,
                },
                economic_qualification: "none: public market dynamics only; no own fill, queue, exit or wealth is identified here",
            },
        )
    }
}

/// Fits the law of a frozen window. Runs on its own thread.
#[derive(Serialize)]
struct HawkesPlan {
    channels: Vec<EventKind>,
    mark_edges: Vec<i64>,
}
/// Fit marked counts on covered receive-time intervals.
struct PublicMarketFit {
    pub fit: fitting::HawkesFit,
    pub time_resolution: f64,
    pub plan_sha256: String,
    pub seed: Option<(mm_core::joint::hawkes::Memory, [f64; mm_core::control::model::MARKET_COVARIATES])>,
    pub last_sampled_trade_ns: Option<u64>,
}

fn fit_public_market(
    runs: &Runs,
    levels: usize,
    last_run_open: bool,
    trade_lots: &[i64],
    deadline: Option<std::time::Instant>,
    cancelled: &std::sync::atomic::AtomicBool,
    between: &mut dyn FnMut(),
) -> Result<PublicMarketFit> {
    let plan = HawkesPlan {
        channels: EventKind::ladder(levels).collect(),
        mark_edges: trade_lots.to_vec(),
    };
    let mut windows = Vec::new();
    let mut endpoints = Vec::new();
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
            if cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("market fit superseded".into()); }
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
            for &(kind, quantity) in &event.marks {
                if kind.ladder_index().is_some_and(|j| j >= plan.channels.len()) { continue; }
                let channel = plan.channels.iter().position(|&k| k == kind)
                    .ok_or("training event outside joint ladder")?;
                window.events.push((event.end, channel, quantity));
            }
            window.end = event.end;
            if event.end > window.start && segment_endpoints.last() != Some(&event.end) {
                segment_endpoints.push(event.end);
            }
            receive_times.push(event.clock_divisor);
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

    // Refuse unsupported physical mark laws before any Fisher work.
    let mut counts=vec![0usize;plan.channels.len()];
    for w in &windows{
        for &(t,j,_) in &w.events{if t>w.start{counts[j]+=1;}}
    }
    if counts.contains(&0) {
        let missing:Vec<_>=plan.channels.iter().zip(&counts).filter_map(|(k,n)|(*n==0).then_some(k)).collect();
        return Err(format!("unsupported requested ladder: missing {missing:?}, eligible counts {counts:?}"));
    }
    let time_resolution = crate::learning_window::timestamp_resolution_ns(receive_times.into_iter())?;
    let request = fitting::HawkesRequest {
        kinds: plan.channels.clone(),
        windows,
        mark_edges: plan.mark_edges.clone(),
        time_resolution,
        covariates: mm_core::control::model::MARKET_COVARIATES,
        execution_latency: time_resolution,
    };
    // The fit stands still between objective evaluations while the event
    // thread has a backlog.
    // It ends at its time budget, or when the host refuses memory, at its
    // best point.
    #[cfg(test)]
    let mut checks = 0usize;
    let mut stop = || {
        use mm_core::joint::numeric::Termination;
        between();
        let expired = deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline);
        #[cfg(test)]
        {
            checks += 1;
            if REFERENCE_CUT.get() == Some(0) { return Some(Termination::Deadline); }
            if expired && REFERENCE_CUT.get().is_some() { REFERENCE_CUT.set(Some(checks)); }
        }
        if cancelled.load(std::sync::atomic::Ordering::Acquire) || expired {
            return Some(Termination::Deadline);
        }
        super::resource_pressure::host_shortage().filter(|cause| !cause.is_cpu()).map(|_| Termination::ResourceRefused)
    };
    let fit = fitting::fit_hawkes_batches(&request, &endpoints, super::background::yield_to_foreground, &mut stop)?;
    if cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("market fit superseded".into()); }
    let open_segment = open_window_index
        .map(|index| &request.windows[index])
        .or(open_zero_duration.as_ref());
    let seed = if let (Some(parameters), Some(window)) = (&fit.parameters, open_segment) {
        use mm_core::joint::hawkes::{Mark, Memory};
        let mut memory = Memory::empty(parameters, window.start)?;
        for &(time, channel, quantity) in &window.events {
            if cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("market fit superseded".into()); }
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
        let covariates = values.as_slice().try_into().map_err(|_| "public seed covariates do not match the market law's")?;
        Some((memory, covariates))
    } else {
        None
    };
    Ok(PublicMarketFit {
        fit,
        time_resolution: request.time_resolution,
        plan_sha256: fingerprint(&(BATCH_OBSERVATION, &plan))?,
        seed,
        last_sampled_trade_ns,
    })
}

fn public_segment(start: f64, covariates: [f64; mm_core::control::model::MARKET_COVARIATES]) -> fitting::EventWindow {
    fitting::EventWindow {
        start,
        end: start,
        events: Vec::new(),
        warmup: Vec::new(),
        covariates: vec![(start, covariates.to_vec())],
    }
}

fn fit(
    policy: &PublicLearning,
    contract: &str,
    instrument: &str,
    runs: Runs,
    window_evicted_records: u64,
    cut: CoreWatermark,
    last_run_serial: Option<u64>,
    mark_bins: &MarkBins,
    mark_forgetting_per_second: Option<f64>,
    last_tick: usize,
    deadline: Option<std::time::Instant>,
    cancelled: &std::sync::atomic::AtomicBool,
    between: &mut dyn FnMut(),
) -> Result<Scored> {
    let window_records = runs.iter().map(|run| run.events.len() as u64).sum();
    let window_ns = window_span(&runs);
    let window_sha256 =
        mm_core::joint::controller::fingerprint(&(WINDOW_FORMAT, policy.time_origin_ns, &runs))?;
    let mark_bins = super::resource_pressure::with_solver_memory(|| {
        mark_bins.select(&runs, mark_forgetting_per_second,
            || cancelled.load(std::sync::atomic::Ordering::Acquire))
    })?;
    let cpu_started = super::resource_pressure::thread_cpu_ns();
    let fitted = fit_public_market(
        &runs,
        last_tick,
        last_run_serial.is_some(),
        &mark_bins.edges,
        deadline,
        cancelled,
        between,
    )?;
    let fit_cpu_ns = cpu_started.zip(super::resource_pressure::thread_cpu_ns()).map(|(from, to)| to.saturating_sub(from));
    let mut fit = fitted.fit;
    let parameters = fit
        .parameters
        .take()
        .ok_or_else(|| format!("public Hawkes fit: {} ({})", fit.status, fit.note))?;
    if !parameters.joint_support() {
        return Err("public Hawkes fit lacks joint support".into());
    }
    if window_records == 0
        || fit.train_events == 0
        || fit.train_packets == 0
        || !parameters.has_excitation()
        || !fitted.time_resolution.is_finite()
        || fitted.time_resolution <= 0.0
    {
        return Err("public Hawkes fit lacks covered packets, time resolution or excitation".into());
    }
    let search = fit.fit.as_ref().ok_or("public Hawkes fit lacks its search")?;
    let (fit_evaluations, fit_termination) = (search.evaluations, search.termination);
    let filter = match fitted.seed {
        Some((memory, covariates)) => OnlineFilter::from_observed_state(
            &parameters,
            ONLINE_CLOCK,
            memory,
            &covariates,
        )?,
        None => OnlineFilter::new(&parameters, ONLINE_CLOCK)?,
    };
    let candidate = MarketCandidate {
        version: CANDIDATE_VERSION,
        instrument: instrument.into(),
        learner_contract: contract.into(),
        time_origin_ns: policy.time_origin_ns,
        parameters_sha256: filter.stats.parameters_sha256.clone(),
        parameters,
        trained_through: cut,
        prospective: None,
        evidence: CandidateEvidence::Warmup(WarmupEvidence {
            shape_covariance: fit.shape_covariance,
            shape_null: fit.shape_null,
            window_sha256,
            window_records,
            window_ns,
            window_evicted_records,
            plan_sha256: fitted.plan_sha256,
            time_resolution: fitted.time_resolution,
            train_events: fit.train_events,
            train_packets: fit.train_packets,
            note: fit.note,
            mark_bins,
            fit_evaluations,
            fisher_rank: fit.fisher_rank, dimension: search.parameters.len(), backtracks: fit.backtracks,
            fit_cpu_ns,
            fit_termination,
        }),
    };
    let score = ProspectiveScore {
        filter,
        ordinal: last_run_serial,
        last_sampled_trade_ns: fitted.last_sampled_trade_ns,
        failure: None,
    };
    Ok(Scored {candidate, frozen: score})
}
