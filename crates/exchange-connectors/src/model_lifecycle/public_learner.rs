//! Public market learning from committed public observations.
//!
//! Cold start: the accepted observations, held as far as the measured memory
//! allows, are fitted whole, and a law the fit identifies is published at
//! once: an identified model's statistical error calibrates and ranks, it is
//! not a qualification for ordinary quotes (final design §7). The published
//! law is then scored prospectively, every later observation predicted
//! before it is observed, against its Poisson reduction (no excitation, the
//! fitted rates). The reference is score-only. While the trainer trails,
//! keep scoring the fitted law and monitor drift. A positive comparison
//! releases the fit window. Lost support or identified drift requires a
//! fresh fit, never a synthesized constant-rate candidate.
//! The law in force learns incrementally; the estimate is published again
//! when its Wald distance from that law, in the estimator's information
//! metric, exceeds its degrees of freedom: the moment estimate of a positive
//! between-estimate variance (`statistics::departure_identified`), below
//! which the law in force is the shrinkage estimate. No record count and no
//! confidence level paces any of it. None of these rules qualifies a law for
//! quoting (§7). The writer validates its installed bundle independently.
use super::*;
use crate::learning_window::{PublicEvent, PublicRun, Spec};
use mm_core::{
    control::model::MarketSupport,
    joint::{
        controller::fingerprint,
        fitting,
        hawkes::{EventKind, Parameters},
        online::OnlineFilter,
        statistics::departure_identified,
    },
};

pub(in crate::model_lifecycle) mod official_mark;
pub(in crate::model_lifecycle) mod depth_levels;

const WINDOW_FORMAT: &str = "public-runs-v5";
const BATCH_OBSERVATION: &str = "covered-exchangeable-packets-v7";
pub(super) const STATUS: &str = "public-learner.json";
pub(super) const STATUS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
const CANDIDATE_VERSION: u32 = 38;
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
    /// Book levels per side of its depth imbalance covariate: the count in
    /// force when its window was collected (`depth_levels::DepthLevels`).
    pub imbalance_levels: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProspectiveEvidence {
    pub scored_through: CoreWatermark,
    pub events: u64,
    pub exposure_seconds: f64,
    pub log_likelihood: f64,
    /// The same observations under the homogeneous Poisson law at the
    /// warmup fit's rates, with the same marks.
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
    /// Receipt span of the fitted window (ns), for training diagnostics.
    window_ns: u64,
    /// Records the memory bound evicted before this fit: the window covers
    /// only what it still held.
    window_evicted_records: u64,
    plan_sha256: String,
    time_resolution: f64,
    train_events: usize,
    train_packets: usize,
    /// Packet intensity times channel share: the reference law the fit
    /// is tested against on what follows its cut.
    poisson_rates: Vec<f64>,
    note: String,
    /// The mark bins of this fit and the evidence that chose them.
    mark_bins: MarkBins,
    /// The fit's objective evaluations, the CPU time its thread spent on it
    /// (ns; None where the host gives no thread clock) and why its search
    /// ended: converged, at its time budget (`FitJob::deadline`), or on a
    /// refused resource. A fit stopped early is its best point, a valid law
    /// that goes through the same trial as any other.
    fit_evaluations: usize,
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
    seed_parameters_sha256: String,
    /// Frozen law from which the incremental estimator started.
    seed_parameters: Parameters,
    seed_cut: CoreWatermark,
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

/// A candidate and its prospective score: the online likelihood of every
/// record accepted since it was fitted.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scored {
    /// Last receipt in a positive-duration interval of the actual fit.
    fitted_through_ns: u64,
    candidate: MarketCandidate,
    score: ProspectiveScore,
}

impl Scored {
    /// The Poisson rates of the warmup fit this trainer started from.
    fn poisson_rates(&self) -> Result<&[f64]> {
        match &self.candidate.evidence {
            CandidateEvidence::Warmup(warmup) => Ok(&warmup.poisson_rates),
            CandidateEvidence::Online(_) => Err("public trainer does not start from a warmup fit".into()),
        }
    }
}

/// The prospective log-likelihood of the scored observations under the
/// homogeneous Poisson law at `rates`, with the marks and the tie
/// multiplicities the online law scored them with: only the intensities
/// differ, Σ_c (n_c ln r_c − r_c E) against Σ_c (Σ ln λ_c − ∫ λ_c).
fn poisson_log_likelihood(stats: &mm_core::joint::online::OnlineStats, rates: &[f64]) -> Option<f64> {
    if rates.len() != stats.channels.len() || rates.iter().any(|rate| !rate.is_finite() || *rate <= 0.0) {
        return None;
    }
    let value = stats.channels.iter().zip(rates).map(|(channel, rate)| {
        channel.events as f64 * rate.ln() - rate * stats.exposure_seconds + channel.log_mark_probability
    }).sum::<f64>() + stats.directions.reference(rates).ok()? + stats.packet_log_factorial - stats.unordered_batch_log_factorial
        - stats.extra_packet_marks as f64 * rates.iter().sum::<f64>().ln();
    value.is_finite().then_some(value)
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
        let event = if let Some(trade) = record.trade {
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
            let kind = match trade.hawkes_kind() {
                Ok(kind) => kind,
                Err(reason) => {
                    self.failure = Some(reason);
                    return;
                }
            };
            let Some(channel) = learned.channels.iter().position(|c| c.kind == kind) else {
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
            Some(&record.covariates),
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
    /// After a refused fit: the `collected` count before which no refit
    /// starts, the refused fit's start plus the records its window held.
    /// Each refit then reads at least twice the records the refused one
    /// read. With c(n) the cost of a fit over n records, the refused fits
    /// before one is adopted cost Σ_k c(n/2^k) ≤ 2·c(n) whenever c(n)/n does
    /// not fall as n grows (each likelihood evaluation reads every record
    /// and the iterations do not decrease with more data); for a cost that
    /// is sublinear in n the bound is c(n)·⌈log₂ n⌉ instead. Either way a
    /// refit no longer starts over one more record as soon as a refusal
    /// returns. This schedules the warmup only: once a law is adopted the
    /// recursive online filter learns every record and no full fit runs
    /// unless its prospective trial rejects it or the depth level count
    /// changes. No record is dropped: the window keeps collecting
    /// meanwhile. 0: none.
    refit_at: u64,
    /// The records the window held when the running fit started.
    fit_read: u64,
    incumbent: Option<MarketCandidate>,
    /// The warmup law fixes the observation basis for the adaptive trainer.
    trainer: Option<(Scored, Parameters)>,
    /// The prospective trial of the fitted law reached its upper bound: the
    /// window is released and no refit follows.
    qualified: bool,
    // One outstanding job until its result is drained. A depth change
    // signals cancellation without admitting a second copy of the window.
    adopting: Option<Arc<std::sync::atomic::AtomicBool>>,
    fits_started: u64,
    fits_refused: u64,
    parameter_publications: u64,
    #[serde(default)]
    qualification_only_publications: u64,
    last_refusal: Option<String>,
    last_decision: Option<String>,
    /// The mark bins in force and their accumulated evidence (`MarkBins`),
    /// as the last adopted fit left them.
    mark_bins: MarkBins,
    /// Last learned discount for the next mark-bin comparison. A warmup
    /// fit starts only after its preceding trainer has been retired.
    #[serde(deserialize_with = "Option::deserialize")]
    mark_discount: Option<f64>,
    /// The depth imbalance's level count and its evidence.
    depth_levels: depth_levels::DepthLevels,
}

#[derive(Serialize)]
struct PublicServiceReport {
    #[serde(flatten)]
    learner: mm_core::joint::service_base::PublicServiceStatus,
    identified_services_refused: u64,
    /// Lone prints at the resting best whose millisecond had no quote: not
    /// identified (their service unobserved), never counted as zero.
    identified_without_quote: u64,
    /// Exchange time (ms) of the last identified service.
    last_identified_ms: Option<u64>,
}

type Runs = imbl::Vector<Arc<PublicRun>>;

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
    mark_forgetting_per_second: f64,
    imbalance_levels: usize,
    /// The window's span: from its first record's receipt to its last
    /// before the cut (ns).
    window_ns: u64,
    /// When the fit's search must end (`with_budget`).
    pub(super) deadline: Option<std::time::Instant>,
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
            self.cut, self.last_run_serial, &self.mark_bins, self.mark_forgetting_per_second, self.imbalance_levels,
            self.deadline, &self.cancelled, between,
        )
    }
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
    fit_running: bool,
    fits_started: u64,
    fits_refused: u64,
    parameter_publications: u64,
    last_refusal: &'a Option<String>,
    last_decision: &'a Option<String>,
    candidate: Option<&'a MarketCandidate>,
    candidate_has_excitation: Option<bool>,
    trainer_qualified: bool,
    trainer_parameters_sha256: Option<&'a str>,
    estimated_parameters_sha256: Option<String>,
    estimated_wald_distance: Option<f64>,
    estimated_wald_degrees: Option<usize>,
    estimated_departure: Option<bool>,
    qualification_only_publications: u64,
    trainer_log_likelihood_gain: Option<f64>,
    /// Prospective score difference during the trial, with no trading authority.
    trial_log_likelihood_ratio: Option<f64>,
    trainer_online: Option<&'a mm_core::joint::online::OnlineStats>,
    /// The public layer of the own-service allocation: the learner's
    /// counters and the identified services the Official-Mark learner could
    /// not record.
    public_service: PublicServiceReport,
    /// The depth imbalance's level count: in force, the candidates held,
    /// those dropped under a memory shortage, the covered-count losses, the
    /// changes, and the leading accumulated gain with its standard error.
    depth_levels: DepthLevelsReport,
    /// None of this is an order outcome or an economic qualification.
    economic_qualification: &'static str,
}

#[derive(Serialize)]
struct DepthLevelsReport {
    in_force: usize,
    candidates: usize,
    dropped: Vec<usize>,
    uncovered: u64,
    changes: u64,
    /// Seconds from the last change to the latest receipt, while no fit
    /// with the new count has been adopted (the window collecting for it:
    /// `window_records`, `window_aggressor_events`); None otherwise.
    collecting_since_change_seconds: Option<f64>,
    leading: Option<(usize, f64, f64, f64)>,
    approximation: &'static str,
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
        self.refit_at = 0;
        self.fits_refused = self.fits_refused.saturating_add(1);
        true
    }

    fn refuse_fit(&mut self, reason: String) {
        self.adopting = None;
        self.refit_at = self.fitted_at.saturating_add(self.fit_read.max(1));
        self.fits_refused = self.fits_refused.saturating_add(1);
        self.last_refusal = Some(reason);
    }

    fn interrupt_scores(&mut self) -> Result<()> {
        self.depth_levels.interrupt();
        if self.adopting.is_some() {
            return Ok(());
        }
        if let Some((trainer, learned)) = &mut self.trainer {
            trainer.score.interrupt(learned);
            if let Some(reason) = &trainer.score.failure {
                return Err(reason.clone());
            }
        }
        Ok(())
    }

    fn active_candidates(
        &self,
    ) -> impl Iterator<Item = (&MarketCandidate, Option<&OnlineFilter>)> {
        self.incumbent
            .iter()
            .map(|candidate| (candidate, None))
            .chain(
                self.trainer
                    .iter()
                    .map(|(trainer, _)| (&trainer.candidate, Some(&trainer.score.filter))),
            )
    }

    fn restart_depth_fit(&mut self, levels: usize, receive_ns: u64, reason: &str) -> Result<()> {
        let gate = self.gate.as_mut().ok_or("public gate was not opened")?;
        gate.set_levels(levels)?;
        self.depth_levels.switch(levels, receive_ns);
        gate.end("depth_levels_changed");
        self.cancel_work();
        if let Some((trainer,_)) = &self.trainer {
            self.mark_discount = Some(trainer.score.filter.stats.estimator.forgetting.rate);
        }
        self.trainer = None;
        self.qualified = false;
        self.runs = Default::default();
        self.refit_at = 0;
        self.held = 0;
        self.aggressors = [0;2];
        self.last_decision = Some(format!("depth imbalance levels {levels} selected by {reason}; collecting a new fit"));
        Ok(())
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
            self.gate = Some(Assembler::new(spec.clone(), self.depth_levels.in_force)?);
        }
        let gate = self.gate.as_mut().ok_or("public gate was not opened")?;
        let receive_ns = batch.frame.receive_ns;
        if receive_ns < self.last_receive_ns {
            gate.end("receive_clock_regressed");
        }
        // The Core journal holds no original wire bytes: canonical identity.
        // The window is held until a law is published.
        let windowing = !self.qualified;
        let piece = gate.push_public(state, batch, core_trade_clock_rejected)?;
        let coverage_open = gate.has_open_run();
        let mut selected_depth = None;
        if let Some(samples) = gate.shorter_depth()
            && let Some(levels) = self.depth_levels.shorten(samples) {
            self.restart_depth_fit(levels, receive_ns, "observed coverage")?;
        }
        if let Some(piece) = piece {
            if !piece.continues || self.run_serial == 0 {
                self.official_mark.interrupt(batch.record_sequence, "public conditioning run changed");
                self.official_mark.interrupt_trades();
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
            // Score only the trainer's closed interval. The current
            // receipt has not yet changed its covariates or packet counts.
            if !piece.continues || self.adopting.is_some() {
                self.depth_levels.interrupt();
            }
            if self.adopting.is_none() && let Some((trainer, learned)) = &self.trainer {
                selected_depth = self.depth_levels.observe(
                    piece.event.end, piece.event.receive_ns, piece.imbalances,
                    learned, &trainer.score.filter.stats,
                )?;
            }
            let event = piece.event;
            self.collected = self.collected.saturating_add(1);
            let ordinal = self.run_serial;
            if self.adopting.is_none() && let Some((trainer, learned)) = &mut self.trainer {
                trainer.score.observe(
                    &event,
                    ordinal,
                    batch.record_sequence,
                    learned,
                );
                if let Some(reason) = &trainer.score.failure {
                    return Err(reason.clone());
                }
            }
            if windowing {
                // A failed or repeatedly rejected fit must not grow
                // its next input indefinitely. Retain the rolling suffix,
                // including the correct covariate at its left boundary.
                let bound = Self::window_limit(state);
                if bound == 0 {
                    self.window_evicted = self.window_evicted.saturating_add(self.held as u64).saturating_add(1);
                    self.runs = Default::default();
                    self.held = 0;
                    self.aggressors = [0; 2];
                } else {
                    // Evict before appending to keep the live suffix bounded.
                    self.evict_beyond(bound - 1);
                    let run = self
                        .runs
                        .back_mut()
                        .ok_or("public window has no open run")?;
                    self.held += 1;
                    for (count, observed) in self.aggressors.iter_mut().zip(event.aggressor_counts()) {
                        *count += observed;
                    }
                    Arc::make_mut(run).events.push_back(Arc::new(event));
                }
            }
        }
        if !coverage_open {
            self.interrupt_scores()?;
            self.official_mark.interrupt(batch.record_sequence, "public conditioning coverage closed");
            self.official_mark.interrupt_trades_for_receipt(batch);
        }
        // The trade stream's own learned forgetting rate (1/s), when an
        // online estimator of it is running.
        let forgetting_rate = self.active_candidates().find_map(|(_, filter)| {
            Some(filter?.stats.estimator.forgetting.rate)
        });
        if coverage_open {
            self.official_mark.observe_trades(batch, forgetting_rate);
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
                        service.receive_ns, service.resting_side, service.price_ticks, service.ordinary_lots,
                        service.touch_before_atoms, service.touch_after_atoms, lot,
                    )?;
                    if let Some(observation) = observation {
                        self.public_service.observe(observation)?;
                    }
                }
                official_mark::IdentifiedEvent::BestMoved { resting_side, price_ticks } => {
                    self.public_service.best_moved(resting_side, price_ticks, receive_ns)?;
                }
                official_mark::IdentifiedEvent::Break => self.public_service.interrupt(),
            }
        }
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
        // A depth switch must not drop this receipt from service,
        // official mark or the current trial's event stream.
        if let Some(levels) = selected_depth {
            self.restart_depth_fit(levels, receive_ns, "prospective evidence")?;
        }
        Ok(())
    }

    fn window_limit(state: &State) -> usize {
        // Charge one run per event even if continuous. Count both Arc
        // headers and handles along with the two owned payloads.
        let event = size_of::<PublicEvent>() + size_of::<Arc<PublicEvent>>();
        let run = size_of::<PublicRun>() + size_of::<Arc<PublicRun>>();
        state.calibration_index_budget_bytes() as usize / (event + run + 4 * size_of::<usize>())
    }

    fn reduce_budget(&mut self, state: &State) {
        let bound = Self::window_limit(state);
        if bound == 0 {
            self.window_evicted = self.window_evicted.saturating_add(self.held as u64);
            self.runs = Default::default();
            self.held = 0;
            self.aggressors = [0; 2];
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
        hash: [u8; 32],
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
            self.position = Some((sequence, hash));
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
                && let Some((seed, learned)) = &mut self.trainer
                && let Ok(next) = mm_core::control::model::model_time(spec.time_origin_ns, frame.receive_ns)
                && seed.score.filter.stats.memory.as_ref().is_none_or(|memory| next > memory.time)
            {
                seed.score.filter.finish_learning_interval(learned)?;
                self.publish()?;
            }
            self.consume(
                spec,
                &batch,
                !frame.batch_trade_time_qualified(before.last_public_trade.as_ref()),
            )?;
        }
        self.position = Some((sequence, hash));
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
            Some((seed, _)) => {
                let stats = &seed.score.filter.stats;
                if seed.score.failure.is_some() || stats.unsupported_events > 0 ||
                    !stats.log_likelihood().is_finite() { return None; }
                if seed.score.ordinal.is_none() { return None; }
                // A declined optimizer step cannot create renewal exposure.
                if !stats.channels.iter().any(|channel| channel.events > 0)
                    || seed.score.filter.completed_learning_exposure().is_none()
                {
                    if candidate.parameters_sha256 != seed.candidate.parameters_sha256 { return None; }
                    let anchor = seed.fitted_through_ns;
                    return (anchor > candidate.time_origin_ns && anchor <= now_ns).then_some(anchor);
                }
                if !(stats.exposure_seconds.is_finite() && stats.exposure_seconds > 0.0) { return None; }
                // Reopening a run sets the memory clock but scores no
                // interval. It cannot roll a pre-gap review into the future.
                if stats.at_initial_boundary { return None; }
                let observed = stats.time.filter(|time| time.is_finite() && *time >= 0.0)?;
                let at = candidate.time_origin_ns.checked_add((observed * 1e9).round() as u64)?;
                // Only accepted, closed intervals support renewal. The
                // current packet and rejected steps are still in the score.
                let span = seed.score.filter.completed_learning_exposure()?;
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
    pub(super) fn public_service_law(&self) -> mm_core::control::model::PublicServiceLaw {
        self.public_service.law()
    }

    pub(super) fn official_mark(&self) -> &official_mark::Learning {
        &self.official_mark
    }

    pub(super) fn fit_running(&self) -> bool {
        self.adopting.is_some()
    }

    /// The warmup fit, when no fitted law is on trial or qualified, none is
    /// running, and the window holds a record the last fit did not read.
    pub(super) fn start_fit(
        &mut self, policy: &PublicLearning, contract: &str, instrument: &str, next_ns: u64,
    ) -> Option<FitJob> {
        // The fit's own necessary condition: it identifies no law with fewer
        // than two events of each aggressor channel.
        let [buys, sells] = self.aggressors;
        if self.qualified
            || self.trainer.is_some()
            || self.adopting.is_some()
            || self.collected == self.fitted_at
            || self.collected < self.refit_at
            || buys < 2
            || sells < 2
        {
            return None;
        }
        if next_ns <= self.last_receive_ns { return None; }
        let next = mm_core::control::model::model_time(policy.time_origin_ns, next_ns).ok()?;
        let last = self.runs.iter().rev().find_map(|run| run.events.back())?;
        if next <= last.end { return None; }
        let (sequence, hash) = self.position?;
        let runs = self.runs.clone();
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
        self.fitted_at = self.collected;
        self.fit_read = self.held as u64;
        self.fits_started += 1;
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.adopting = Some(Arc::clone(&cancelled));
        Some(FitJob {
            cancelled,
            policy: policy.clone(),
            contract: contract.into(),
            instrument: instrument.into(),
            runs,
            window_evicted_records: self.window_evicted,
            cut,
            last_run_serial,
            mark_bins: self.mark_bins.clone(),
            // The mark law's forgetting rate the online estimator learned,
            // the rate the bins' evidence ages at (0 before one exists).
            mark_forgetting_per_second: self.mark_discount.unwrap_or(0.0),
            imbalance_levels: self.gate.as_ref().map_or(self.depth_levels.in_force, crate::learning_window::Assembler::levels),
            window_ns,
            deadline: None,
        })
    }

    pub(super) fn adopt(&mut self, outcome: Result<Scored>) -> Result<()> {
        if self.drain_cancelled() { return Ok(()); }
        if self.adopting.take().is_none() {
            return Err("public fit result lacks its adoption state".into());
        }
        let mut trainer = match outcome {
            Ok(t) => t,
            Err(reason) => { self.refuse_fit(reason); return Ok(()); }
        };
        let mut learned = trainer.candidate.parameters.clone();
        if trainer.candidate.imbalance_levels != self.depth_levels.in_force {
            self.refuse_fit("depth coverage changed while fitting".into());
            self.refit_at = 0;
            return Ok(());
        }
        let candidate = trainer.candidate.clone();
        // Start prospective scoring at adoption, across no unobserved interval.
        trainer.score.interrupt(&mut learned);
        if let Some(reason) = &trainer.score.failure { return Err(reason.clone()); }
        self.last_decision = Some(format!(
            "published warmup law {} fitted through record {}; its prospective trial runs",
            candidate.parameters_sha256, candidate.trained_through.sequence
        ));
        if let CandidateEvidence::Warmup(warmup) = &candidate.evidence {
            self.mark_bins = warmup.mark_bins.clone();
        }
        self.incumbent = Some(candidate);
        self.depth_levels.reset_fit();
        self.trainer = Some((trainer, learned));
        self.parameter_publications += 1;
        self.last_refusal = None;
        self.refit_at = 0;
        Ok(())
    }

    /// The prospective evidence of the trainer at the current cut: the
    /// likelihood of the sequence of its predictable online parameters and
    /// of the Poisson law on the same observations.
    fn prospective_evidence(&self, cut: &CoreWatermark) -> Result<Option<ProspectiveEvidence>> {
        let Some((seed, _)) = &self.trainer else {
            return Ok(None);
        };
        let stats = &seed.score.filter.stats;
        let events = stats.channels.iter().map(|channel| channel.events).sum::<u64>();
        if !(events > 0 && stats.exposure_seconds > 0.0 && stats.exposure_seconds.is_finite()
            && stats.log_likelihood().is_finite())
        {
            return Ok(None);
        }
        let poisson = poisson_log_likelihood(stats, seed.poisson_rates()?)
            .ok_or("public trainer's Poisson reference likelihood is undefined")?;
        Ok(Some(ProspectiveEvidence {
            scored_through: cut.clone(),
            events,
            exposure_seconds: stats.exposure_seconds,
            log_likelihood: stats.log_likelihood(),
            poisson_log_likelihood: poisson,
        }))
    }

    /// Publish what the trainer has earned at this cut. Returns whether the
    /// published law changed.
    ///
    /// The constant-rate reference never enters the publisher. A negative
    /// score alone does not identify a change of arrival regime.
    ///
    /// Learning: the learned estimate replaces the law in force when its
    /// Wald distance from it in the estimator's information metric exceeds
    /// its degrees of freedom (`ProjectedNaturalGradient::information_distance`,
    /// `statistics::departure_identified`): the moment estimate of a
    /// positive between-estimate variance; at or below it the law in force
    /// is the shrinkage estimate.
    fn publish(&mut self) -> Result<bool> {
        let (Some((seed, _)), Some((sequence, hash))) = (&self.trainer, &self.position) else {
            return Ok(false);
        };
        let cut = CoreWatermark { sequence: *sequence, chain_hash: mm_core::journal::hex(hash) };
        if seed.score.filter.stats.unsupported_events != 0 {
            let reason = format!("public law {} lost prospective support; refitting", seed.candidate.parameters_sha256);
            return self.refute_trial(reason).map(|()| true);
        }
        let prospective = self.prospective_evidence(&cut)?;
        // Silence contributes a compensator, but cannot qualify an
        // adaptive replacement before any prospective trade was scored.
        if !self.qualified && prospective.is_none() {
            return Ok(false);
        }
        let mut newly_qualified = false;
        if !self.qualified && let Some(evidence) = &prospective {
            let ratio = evidence.log_likelihood - evidence.poisson_log_likelihood;
            if !ratio.is_finite() { return Err("nonfinite prospective likelihood difference".into()); }
            if ratio < 0.0 {
                let stats = &seed.score.filter.stats;
                let CandidateEvidence::Warmup(warmup) = &seed.candidate.evidence else {
                    return Err("public trial lacks warmup evidence".into());
                };
                // One clock-rate contrast and C-1 conditional channel-share
                // contrasts. Tied marks do not create extra arrival exposure.
                let rate = warmup.poisson_rates.iter().sum::<f64>();
                let training = warmup.train_packets as f64 / rate;
                let exposure = stats.exposure_seconds;
                let marks = stats.channels.iter().map(|c| c.events as f64).sum::<f64>();
                let packets = marks - stats.extra_packet_marks as f64;
                let expected = rate * exposure;
                let mut score = (packets - expected).powi(2) / (expected + packets * (exposure / training));
                let prior = warmup.train_events as f64;
                if marks > 0. {
                    // Conditional on packet sizes, the covariance of channel
                    // counts is (M + ρ Σ K(K−1)) (diag(p) − ppᵀ). Scale
                    // each sample's contribution to the two-sample Pearson
                    // denominator separately. The clock above counts packets.
                    let law = &seed.candidate.parameters;
                    let prior_pairs = law.packet_sizes.iter().map(|&(k, count)| {
                        count as f64 * k as f64 * (k - 1) as f64
                    }).sum::<f64>();
                    let prior_inflation = 1.0 + law.shared_direction * prior_pairs / prior;
                    let inflation = 1.0 + stats.directions.rho * stats.ordered_packet_pairs as f64 / marks;
                    for (channel, intensity) in stats.channels.iter().zip(&warmup.poisson_rates) {
                        let observed = channel.events as f64;
                        let expected = intensity / rate * marks;
                        let variance = expected * inflation + observed * (marks / prior) * prior_inflation;
                        score += (observed - expected).powi(2) / variance;
                    }
                }
                if !(training.is_finite() && training > 0.0 && score.is_finite()) {
                    return Err("invalid public reference rate comparison".into());
                }
                if departure_identified(score, stats.channels.len()) {
                    let reason = format!("prospective rate departure from the Poisson reference ({score:e}); refitting");
                    return self.refute_trial(reason).map(|()| true);
                }
                // A trial remains a trial. Do not freeze its published
                // coefficients at the very first fit if Wald identifies
                // a change on the same continuously observed basis.
            }
            if ratio > 0.0 {
                newly_qualified = true;
                self.qualified = true;
                self.runs = Default::default();
                self.held = 0;
                self.aggressors = [0; 2];
                self.last_decision = Some(format!(
                    "warmup law {} predicted later observations better than its Poisson reduction (prospective log-likelihood ratio {ratio:e}); window released",
                    seed.candidate.parameters_sha256,
                ));
            }
        }
        // A positive prospective comparison belongs to the public law
        // even if its parameter displacement is too small for a Wald
        // update. Preserve the fitted parameters and their training data.
        // A simultaneous adaptive publication carries this same evidence.
        let Some((seed, learned)) = &self.trainer else { return Ok(false) };
        let Some(incumbent) = &mut self.incumbent else { return Ok(false) };
        let update = seed.score.filter.completed_learning_exposure()
            .map(|exposure| (&seed.score.filter.stats.estimator, exposure));
        let departure = match update {
            Some((estimator, _)) => {
                let (distance, degrees) = estimator.information_distance(learned, &incumbent.parameters)?;
                departure_identified(distance, degrees).then_some((distance, degrees))
            }
            None => None,
        };
        let Some(((estimator, exposure_seconds), (distance, degrees))) = update.zip(departure) else {
            if newly_qualified {
                // Qualification consumes later evidence, not a refit.
                incumbent.prospective = prospective;
                self.qualification_only_publications += 1;
            }
            return Ok(newly_qualified);
        };
        let identity = fingerprint(learned)?;
        learned.validate(0.0, 10000)?;
        let candidate = MarketCandidate {
            version: CANDIDATE_VERSION,
            instrument: seed.candidate.instrument.clone(),
            learner_contract: seed.candidate.learner_contract.clone(),
            time_origin_ns: seed.candidate.time_origin_ns,
            parameters: learned.clone(),
            parameters_sha256: identity,
            trained_through: cut,
            imbalance_levels: seed.candidate.imbalance_levels,
            evidence: CandidateEvidence::Online(OnlineEvidence {
                seed_parameters_sha256: seed.candidate.parameters_sha256.clone(),
                seed_parameters: seed.candidate.parameters.clone(),
                seed_cut: seed.candidate.trained_through.clone(),
                updates: estimator.updates,
                exposure_seconds,
            }),
            prospective: prospective.filter(|_| self.qualified),
        };
        self.last_decision = Some(format!(
            "published adaptive law {}: Wald distance {distance:e} from the law in force on {degrees} degrees of freedom",
            candidate.parameters_sha256,
        ));
        self.incumbent = Some(candidate);
        self.parameter_publications += 1;
        Ok(true)
    }

    /// Retire only the failed learner candidate. A new fit must include
    /// later observations. No synthetic model or publication is counted.
    fn refute_trial(&mut self, reason: String) -> Result<()> {
        let (seed, _) = self.trainer.take().ok_or("public trial without a trainer")?;
        self.depth_levels.reset_fit();
        self.mark_discount = Some(seed.score.filter.stats.estimator.forgetting.rate);
        self.qualified = false;
        self.incumbent = None;
        self.last_decision = Some(reason.clone());
        self.fits_refused += 1;
        self.last_refusal = Some(reason);
        Ok(())
    }

    pub(super) fn begin_live(&mut self, cut: (u64, [u8; 32])) {
        self.position = Some(cut);
    }

    /// The operator status, encoded on the event thread; the background
    /// thread writes it.
    pub(super) fn status(&self, contract: &str, started_at: u64) -> Result<Vec<u8>> {
        let fit_running = self.fit_running();
        let trainer_log_likelihood_gain = self.trainer.as_ref()
            .and_then(|(trainer, _)| {
                let stats = &trainer.score.filter.stats;
                let poisson = poisson_log_likelihood(stats, trainer.poisson_rates().ok()?)?;
                Some(stats.log_likelihood() - poisson)
            });
        let trial_log_likelihood_ratio = trainer_log_likelihood_gain.filter(|_| !self.qualified);
        // Report the current gap to the candidate, never an installation.
        // New packet support can imply +infinity: JSON gets the departure
        // flag and degrees, not a fabricated finite distance.
        let distance = self.trainer.as_ref().zip(self.incumbent()).and_then(|((seed, learned), law)| {
            seed.score.filter.completed_learning_exposure()?;
            seed.score.filter.stats.estimator.information_distance(learned, &law.parameters).ok()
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
                depth_levels: DepthLevelsReport {
                    in_force: self.depth_levels.in_force,
                    candidates: self.depth_levels.candidates(),
                    dropped: self.depth_levels.dropped.clone(),
                    uncovered: self.depth_levels.uncovered,
                    changes: self.depth_levels.changes,
                    collecting_since_change_seconds: self.depth_levels.changed_ns
                        .filter(|_| self.trainer.is_none() && !self.qualified)
                        .map(|changed| self.last_receive_ns.saturating_sub(changed) as f64 / 1e9),
                    // (count, gain, standard error, effective samples)
                    leading: self.depth_levels.gains.iter().max_by(|a, b| a.1.sum.total_cmp(&b.1.sum))
                        .map(|(levels, gain)| (*levels, gain.sum, gain.standard_error().unwrap_or(0.0), gain.effective_samples())),
                    approximation: "the counts are compared with the excitation of the law in force and their own baseline weights; the next full fit estimates the excitation with the chosen count",
                },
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
                fit_running,
                fits_started: self.fits_started,
                fits_refused: self.fits_refused,
                parameter_publications: self.parameter_publications,
                qualification_only_publications: self.qualification_only_publications,
                estimated_wald_distance: distance.map(|(d, _)| d).filter(|d| d.is_finite()),
                estimated_wald_degrees: distance.map(|(_, k)| k),
                estimated_departure: distance.map(|(d, k)| departure_identified(d, k)),
                estimated_parameters_sha256: self.trainer.as_ref()
                    .map(|(_, learned)| fingerprint(learned)).transpose()?,
                last_refusal: &self.last_refusal,
                last_decision: &self.last_decision,
                candidate: self.incumbent(),
                trial_log_likelihood_ratio,
                candidate_has_excitation: self.incumbent().map(|law|
                    law.parameters.excitation.iter().flatten().flatten().any(|&a| a != 0.)),
                trainer_qualified: self.qualified,
                trainer_parameters_sha256: self.trainer.as_ref()
                    .map(|(trainer, _)| trainer.candidate.parameters_sha256.as_str()),
                trainer_log_likelihood_gain,
                trainer_online: self
                    .trainer
                    .as_ref()
                    .map(|(trainer, _)| &trainer.score.filter.stats),
                public_service: PublicServiceReport {
                    learner: self.public_service.status(),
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
struct HawkesChannelPlan {
    kind: EventKind,
    aggressor_side: i8,
}

#[derive(Serialize)]
struct HawkesPlan {
    channels: [HawkesChannelPlan; 2],
    mark_edges: Vec<i64>,
}

fn aggressor_hawkes_plan(trade_lots: &[i64]) -> HawkesPlan {
    HawkesPlan {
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
    }
}
/// Fit marked counts on covered receive-time intervals.
struct PublicMarketFit {
    pub fitted_through_ns: u64,
    pub fit: fitting::HawkesFit,
    pub time_resolution: f64,
    pub plan_sha256: String,
    pub seed: Option<(mm_core::joint::hawkes::Memory, [f64; mm_core::control::model::MARKET_COVARIATES])>,
    pub last_sampled_trade_ns: Option<u64>,
}

fn fit_public_market(
    runs: &Runs,
    last_run_open: bool,
    trade_lots: &[i64],
    deadline: Option<std::time::Instant>,
    cancelled: &std::sync::atomic::AtomicBool,
    between: &mut dyn FnMut(),
) -> Result<PublicMarketFit> {
    let plan = aggressor_hawkes_plan(trade_lots);
    let mut windows = Vec::new();
    let mut endpoints = Vec::new();
    let mut receive_times = Vec::new();
    let mut fitted_through_ns = None;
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
            if cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("depth fit superseded".into()); }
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
            if event.end > window.start {
                fitted_through_ns = Some(event.receive_ns);
            }
            if event.end > window.start && segment_endpoints.last() != Some(&event.end) {
                segment_endpoints.push(event.end);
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

    let time_resolution = crate::learning_window::timestamp_resolution_ns(receive_times.into_iter())?;
    let request = fitting::HawkesRequest {
        kinds: plan.channels.iter().map(|channel| channel.kind).collect(),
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
    let mut stop = || {
        use mm_core::joint::numeric::Termination;
        between();
        if cancelled.load(std::sync::atomic::Ordering::Acquire)
            || deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Some(Termination::Deadline);
        }
        super::resource_pressure::host_shortage().filter(|cause| !cause.is_cpu()).map(|_| Termination::ResourceRefused)
    };
    let fit = fitting::fit_hawkes_batches(&request, &endpoints, super::background::yield_to_foreground, &mut stop)?;
    if cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("depth fit superseded".into()); }
    let open_segment = open_window_index
        .map(|index| &request.windows[index])
        .or(open_zero_duration.as_ref());
    let seed = if let (Some(parameters), Some(window)) = (&fit.parameters, open_segment) {
        use mm_core::joint::hawkes::{Mark, Memory};
        let mut memory = Memory::empty(parameters, window.start)?;
        for &(time, channel, quantity) in &window.events {
            if cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("depth fit superseded".into()); }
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
        fitted_through_ns: fitted_through_ns.ok_or("public fit has no covered interval")?,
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
    mark_forgetting_per_second: f64,
    imbalance_levels: usize,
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
    if window_records == 0
        || fit.train_events == 0
        || fit.poisson_rates.len() != parameters.channels.len()
        || fit.poisson_rates.iter().any(|rate| !rate.is_finite() || *rate <= 0.0)
        || !fitted.time_resolution.is_finite()
        || fitted.time_resolution <= 0.0
    {
        return Err("public Hawkes fit lacks its covered events or Poisson reference".into());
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
        imbalance_levels,
        evidence: CandidateEvidence::Warmup(WarmupEvidence {
            window_sha256,
            window_records,
            window_ns,
            window_evicted_records,
            plan_sha256: fitted.plan_sha256,
            time_resolution: fitted.time_resolution,
            train_events: fit.train_events,
            train_packets: fit.train_packets,
            poisson_rates: fit.poisson_rates,
            note: fit.note,
            mark_bins,
            fit_evaluations,
            fit_cpu_ns,
            fit_termination,
        }),
    };
    Ok(Scored {
        fitted_through_ns: fitted.fitted_through_ns,
        candidate,
        score: ProspectiveScore {
            filter,
            ordinal: last_run_serial,
            last_sampled_trade_ns: fitted.last_sampled_trade_ns,
            failure: None,
        },
    })
}
