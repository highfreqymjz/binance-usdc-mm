//! Public market learning from committed public observations.
//!
//! Cold start: the accepted observations, held as far as the measured memory
//! allows, are fitted whole, and a law the fit identifies is published at
//! once: an identified model's statistical error calibrates and ranks, it is
//! not a qualification for ordinary quotes (final design §7). The published
//! law is then scored prospectively, every later observation predicted
//! before it is observed. Release the fit window once the trainer has
//! scored a complete covered packet. Lost support requires a fresh fit.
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

const WINDOW_FORMAT: &str = "joint-ladder-runs-v6";
const BATCH_OBSERVATION: &str = "joint-ladder-packets-v9";
pub(super) const STATUS: &str = "public-learner.json";
pub(super) const STATUS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
const CANDIDATE_VERSION: u32 = 44;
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
    pub(super) seed_parameters: Parameters,
    seed_cut: CoreWatermark,
    pub(super) updates: u64,
    pub(super) shape_covariance: Vec<Vec<f64>>,
    pub(super) information: Vec<Vec<f64>>,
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

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProspectiveScore {
    comparison: mm_core::joint::comparison::Comparison,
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
        seed: Option<&Parameters>,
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
        // Project onto the installed event domain. Out-of-domain prints
        // are never reassigned to the touch.
        let packet:Vec<_>=record.marks.iter().filter_map(|&(kind,lots)|
            learned.channel_index(kind).map(|channel|(channel,lots))).collect();
        let events = packet.as_slice();
        if let Err(reason) = self.filter.collect_learning_events(learned, time, events)
        {
            self.failure = Some(reason);
            return;
        }
        // The current batch is still pending. Only completed earlier
        // intervals can change the parameters used to score it.
        if let Some(seed) = seed { self.comparison.observe(&self.filter.stats,learned,seed,time,events); }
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
    // Wake on new marked evidence, not on a window's worth of empty frames.
    last_marked_record:u64,
    last_deep_record:u64,
    window_channels:Vec<u64>,
    compacted_records:u64,
    /// The records the window held when the running fit started.
    fit_read: u64,
    incumbent: Option<MarketCandidate>,
    /// The warmup law fixes the observation basis for the adaptive trainer.
    trainer: Option<(Scored, Parameters)>,
    /// At least one complete covered packet has been scored after adoption.
    qualified: bool,
    // One outstanding job until its result is drained. A depth change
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
    mark_forgetting_per_second: Option<f64>,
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
    window_channel_counts:Vec<(EventKind,u64)>,
    compacted_records:u64,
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
    trainer_adapting: bool,
    trainer_connected: Option<bool>,
    trainer_accepted_seconds: Option<f64>,
    trainer_accepted_updates: Option<u64>,
    missing_prospective_channels: Option<Vec<EventKind>>,
    trainer_log_likelihood: Option<f64>,
    gain_nats_per_event_vs_frozen_hawkes: Option<f64>,
    comparison_failure: Option<&'a str>,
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
    leading: Option<(usize, f64, Option<f64>, f64)>,
    scoring: &'static str,
}

fn adaptive_evidence(seed:&Parameters, learned: &Parameters, stats: &mm_core::joint::online::OnlineStats) -> bool {
    let changes=learned.excitation_changes(seed);
    learned.connected_ladder() && changes.len()==learned.channels.len()
        && changes.iter().all(|x|x.is_finite() && *x>0.) && learned.book_refresh_hz > 0.
        && stats.estimator.updates > 0 && stats.unsupported_events == 0
        && learned.scored_ladder(stats.channels.iter().map(|c|c.events))
        && stats.exposure_seconds > 0. && stats.log_likelihood().is_finite()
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
        self.last_refusal = Some(reason);
    }

    fn interrupt_scores(&mut self) -> Result<()> {
        self.depth_levels.interrupt();
        if self.adopting.is_some() && !self.qualified {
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
        self.held = 0; self.window_channels.clear();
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
        // Keep observing deeper rows while a narrower law is in service.
        let windowing = !self.qualified || self.incumbent.as_ref().is_some_and(|c|
            c.parameters.channels.len()/6<=self.depth_levels.in_force);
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
                    &piece.event, self.run_serial, batch.record_sequence, &piece.imbalances,
                    learned, &trainer.score,
                )?;
            }
            let mut event = piece.event;
            self.collected = self.collected.saturating_add(1);
            let ordinal = self.run_serial;
            if (self.adopting.is_none() || self.qualified) && let Some((trainer, learned)) = &mut self.trainer {
                trainer.score.observe(
                    &event,
                    Some(&trainer.candidate.parameters),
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
                let bound = self.window_limit(state);
                if bound == 0 {
                    self.window_evicted = self.window_evicted.saturating_add(self.held as u64).saturating_add(1);
                    self.runs = Default::default();
                    self.held = 0; self.window_channels.clear();
                    self.aggressors = [0; 2];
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
                        self.window_channels.resize((self.depth_levels.in_force+1)*6,0);
                        for &(kind,_) in &event.marks{
                            if let Some(j)=kind.ladder_index(){
                                self.window_channels[j]+=1;
                                if self.incumbent.as_ref().is_some_and(|c| j>=c.parameters.channels.len()){
                                    self.last_deep_record=self.collected;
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
                        service.receive_ns, service.resting_side, service.price_ticks, service.distance_ticks, service.ordinary_lots,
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
            // A deeper fit must at least fit the dense square Fisher factor.
            // Never truncate the fitted matrix to make a proposal affordable.
            let n = levels.saturating_add(1).saturating_mul(6);
            let dimension = n.saturating_add(1).saturating_pow(2).saturating_mul(2);
            let bytes = dimension.saturating_pow(2).saturating_mul(size_of::<f64>());
            if levels > self.depth_levels.in_force && bytes > state.calibration_index_budget_bytes() as usize {
                self.last_refusal = Some(format!("joint Fisher at depth {levels} needs at least {bytes} bytes"));
            } else if self.qualified {
                self.restart_depth_fit(levels, receive_ns, "prospective evidence")?;
            }
        }
        Ok(())
    }

    fn window_limit(&self, state: &State) -> usize {
        // Charge one run per event even if continuous. Count both Arc
        // headers and handles along with the two owned payloads.
        let event = size_of::<PublicEvent>() + size_of::<Arc<PublicEvent>>();
        let run = size_of::<PublicRun>() + size_of::<Arc<PublicRun>>();
        let marks = self.depth_levels.in_force.saturating_add(1)
            .saturating_mul(4 * size_of::<(EventKind, i64)>());
        state.calibration_index_budget_bytes() as usize / marks.saturating_add(event + run + 4 * size_of::<usize>())
    }

    fn reduce_budget(&mut self, state: &State) {
        let bound = self.window_limit(state);
        if bound == 0 {
            self.window_evicted = self.window_evicted.saturating_add(self.held as u64);
            self.runs = Default::default();
            self.held = 0; self.window_channels.clear();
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
        // Both aggressors must have observed marks. The fit checks each fitted channel.
        let [buys, sells] = self.aggressors;
        // Continue scoring the installed basis during a wider batch fit.
        let expanding = self.qualified && self.last_deep_record > self.fitted_at
            && self.incumbent.as_ref().is_some_and(|c| self.window_channels.chunks_exact(6)
                .take_while(|row| !row.contains(&0)).count() > c.parameters.channels.len()/6);
        if (!expanding && (self.qualified || self.trainer.is_some()))
            || self.adopting.is_some()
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
            mark_forgetting_per_second: self.mark_discount,
            imbalance_levels: self.gate.as_ref().map_or(self.depth_levels.in_force, crate::learning_window::Assembler::levels),
            window_ns,
            deadline: None,
        })
    }

    pub(super) fn adopt(&mut self, outcome: Result<Scored>) {
        if self.drain_cancelled() { return; }
        if self.adopting.take().is_none() {
            self.refuse_fit("public fit result lacks its adoption state".into());
            return;
        }
        let mut trainer = match outcome {
            Ok(t) => t,
            Err(reason) => { self.refuse_fit(reason); return; }
        };
        let mut learned = trainer.candidate.parameters.clone();
        if trainer.candidate.imbalance_levels != self.depth_levels.in_force {
            self.refuse_fit("depth coverage changed while fitting".into());
            return;
        }
        if self.qualified && self.incumbent.as_ref().is_some_and(|c|
            c.parameters.channels.len() >= learned.channels.len()) {
            self.refuse_fit("no wider causal channel support".into());
            return;
        }
        let candidate = trainer.candidate.clone();
        // Start prospective scoring at adoption, across no unobserved interval.
        trainer.score.interrupt(&mut learned);
        if let Some(reason) = trainer.score.failure.take() {
            self.refuse_fit(reason);
            return;
        }
        self.last_decision = Some(format!(
            "fitted joint seed {} through record {}; awaiting adaptive evidence",
            candidate.parameters_sha256, candidate.trained_through.sequence
        ));
        if let CandidateEvidence::Warmup(warmup) = &candidate.evidence {
            self.mark_bins = warmup.mark_bins.clone();
        }
        self.depth_levels.reset_fit();
        self.qualified = false;
        self.trainer = Some((trainer, learned));
        self.last_refusal = None;
    }

    /// Predictable marked Hawkes likelihood through the last closed packet.
    fn prospective_evidence(&self, cut: &CoreWatermark) -> Result<Option<ProspectiveEvidence>> {
        let Some((seed, _)) = &self.trainer else {
            return Ok(None);
        };
        let stats = &seed.score.filter.stats;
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

    /// Publish what the trainer has earned at this cut. Returns whether the
    /// published law changed.
    ///
    /// Learning: the learned estimate replaces the law in force when its
    /// Wald distance from it in the estimator's information metric exceeds
    /// its degrees of freedom (`ProjectedNaturalGradient::information_distance`,
    /// `statistics::departure_identified`): the moment estimate of a
    /// positive between-estimate variance; at or below it the law in force
    /// is the shrinkage estimate.
    fn publish(&mut self) -> Result<bool> {
        let (Some((seed, learned)), Some((sequence, hash))) = (&self.trainer, &self.position) else {
            return Ok(false);
        };
        let cut = CoreWatermark { sequence: *sequence, chain_hash: mm_core::journal::hex(hash) };
        if !learned.has_excitation() {
            return self.refute_trial("online fit lost all Hawkes excitation".into()).map(|()| true);
        }
        if seed.score.filter.stats.unsupported_events != 0 {
            let reason = format!("public law {} lost prospective support; refitting", seed.candidate.parameters_sha256);
            return self.refute_trial(reason).map(|()| true);
        }
        let prospective = self.prospective_evidence(&cut)?;
        // Silence contributes a compensator, but cannot qualify an
        // adaptive replacement before any prospective trade was scored.
        // An interruption clears current_packet_size. Counts accumulated
        // before a gap cannot close a packet in the next coverage segment.
        if prospective.is_none() || (!self.qualified && seed.score.filter.stats.current_packet_size == 0) {
            return Ok(false);
        }
        let stats = &seed.score.filter.stats;
        let Some(exposure_seconds) = seed.score.filter.completed_learning_exposure() else { return Ok(false) };
        let estimator = &stats.estimator;
        if !adaptive_evidence(&seed.candidate.parameters, learned, stats) { return Ok(false); }
        let prior = self.incumbent.as_ref().filter(|_| self.qualified)
            .map_or(&seed.candidate.parameters, |c| &c.parameters);
        let (distance, degrees) = estimator.information_distance(learned, prior)?;
        if self.qualified && !departure_identified(distance, degrees) { return Ok(false); }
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
                shape_covariance: match &seed.candidate.evidence {
                    CandidateEvidence::Warmup(e)=>e.shape_covariance.clone(),
                    CandidateEvidence::Online(e)=>e.shape_covariance.clone(),
                },
                information: estimator.information_factors.clone(),
                exposure_seconds,
            }),
            prospective,
        };
        self.last_decision = Some(format!(
            "published adaptive law {}: Wald distance {distance:e} from the law in force on {degrees} degrees of freedom",
            candidate.parameters_sha256,
        ));
        if !self.qualified {
            self.qualified = true;
            if candidate.parameters.channels.len()/6>self.depth_levels.in_force{
            self.runs = Default::default();
            self.held = 0; self.window_channels.clear();
            self.aggressors = [0; 2];
            }
        }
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
        if self.qualified { self.incumbent = None; }
        self.qualified = false;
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
        let trainer_log_likelihood = self.trainer.as_ref().and_then(|(trainer, _)| {
            let stats = &trainer.score.filter.stats;
            let value = stats.log_likelihood();
            (stats.exposure_seconds > 0. && stats.unsupported_events == 0 && value.is_finite()).then_some(value)
        });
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
                        .map(|(levels, gain)| (*levels, gain.sum, gain.standard_error(), gain.effective_samples())),
                    scoring: "paired online marked Hawkes likelihood with independent parameters and memory per depth",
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
                compacted_records:self.compacted_records,
                window_channel_counts:EventKind::ladder(self.depth_levels.in_force).zip(self.window_channels.iter().copied()).collect(),
                fit_running,
                fits_started: self.fits_started,
                fits_refused: self.fits_refused,
                parameter_publications: self.parameter_publications,
                trainer_accepted_updates: self.trainer.as_ref().map(|(seed, _)| seed.score.filter.stats.estimator.updates),
                missing_prospective_channels: self.trainer.as_ref().map(|(seed, learned)| {
                    learned.channels.iter().enumerate().filter_map(|(i, c)| {
                        (!seed.score.filter.stats.channels.get(i).is_some_and(|v| v.events > 0)).then_some(c.kind)
                    }).collect()
                }),
                trainer_accepted_seconds: self.trainer.as_ref().and_then(|(seed, _)| seed.score.filter.completed_learning_exposure()),
                trainer_connected: self.trainer.as_ref().map(|(_, p)| p.connected_ladder()),
                trainer_adapting: self.trainer.as_ref().is_some_and(|(seed, learned)|
                    seed.score.filter.completed_learning_exposure().is_some()
                    && adaptive_evidence(&seed.candidate.parameters, learned, &seed.score.filter.stats)),
                estimated_wald_distance: distance.map(|(d, _)| d).filter(|d| d.is_finite()),
                estimated_wald_degrees: distance.map(|(_, k)| k),
                estimated_departure: distance.map(|(d, k)| departure_identified(d, k)),
                estimated_parameters_sha256: self.trainer.as_ref()
                    .map(|(_, learned)| fingerprint(learned)).transpose()?,
                last_refusal: &self.last_refusal,
                last_decision: &self.last_decision,
                candidate: self.incumbent(),
                candidate_has_excitation: self.incumbent().map(|law|
                    law.parameters.has_excitation()),
                trainer_qualified: self.qualified,
                trainer_parameters_sha256: self.trainer.as_ref()
                    .map(|(trainer, _)| trainer.candidate.parameters_sha256.as_str()),
                trainer_log_likelihood,
                gain_nats_per_event_vs_frozen_hawkes: self.trainer.as_ref().and_then(|(t,_)|
                    t.score.comparison.per_event(&t.score.filter.stats)),
                comparison_failure:self.trainer.as_ref().and_then(|(t,_)|t.score.comparison.failure.as_deref()),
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
struct HawkesPlan {
    channels: Vec<EventKind>,
    mark_edges: Vec<i64>,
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
    levels: usize,
    last_run_open: bool,
    trade_lots: &[i64],
    deadline: Option<std::time::Instant>,
    cancelled: &std::sync::atomic::AtomicBool,
    between: &mut dyn FnMut(),
) -> Result<PublicMarketFit> {
    let mut plan = HawkesPlan {
        channels: EventKind::ladder(levels).collect(),
        mark_edges: trade_lots.to_vec(),
    };
    // Expanding the response basis requires distinct price nodes on each
    // new side. Repeated prints in one exchange millisecond are one node.
    let mut first_node = vec![None; plan.channels.len()];
    let mut independent = vec![false; plan.channels.len()];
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
            for &(kind, quantity) in &event.marks {
                let channel = plan.channels.iter().position(|&k| k == kind)
                    .ok_or("training event outside joint ladder")?;
                if channel >= 6 && kind.trade_direction().is_some() && event.end > window.start
                    && let Some(ms) = event.trade.as_ref().and_then(|t| t.transaction_ms)
                {
                    let first = first_node[channel].get_or_insert(ms);
                    independent[channel] |= *first != ms;
                }
                window.events.push((event.end, channel, quantity));
            }
            window.end = event.end;
            if event.end > window.start {
                fitted_through_ns = Some(event.receive_ns);
            }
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

    // Price support and imbalance depth have different units. Estimate
    // the largest contiguous ladder whose physical mark laws exist.
    let mut counts=vec![0usize;plan.channels.len()];
    for w in &windows{
        for &(t,j,_) in &w.events{if t>w.start{counts[j]+=1;}}
    }
    let width = counts.chunks_exact(6).enumerate().take_while(|&(d, row)| {
        !row.contains(&0) && (d == 0 || (independent[6*d] && independent[6*d+1]))
    }).count()*6;
    if width==0{
        let missing:Vec<_>=plan.channels.iter().zip(&counts).take(6).filter_map(|(k,n)|(*n==0).then_some(k)).collect();
        return Err(format!("no identifiable touch law: missing {missing:?}, eligible counts {counts:?}"));
    }
    plan.channels.truncate(width);
    for w in windows.iter_mut().chain(open_zero_duration.iter_mut()){
        w.events.retain(|&(_,j,_)|j<width);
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
    mark_forgetting_per_second: Option<f64>,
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
        imbalance_levels,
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
    if !parameters.joint_support() || parameters.book_refresh_hz <= 0. {
        return Err("public Hawkes fit needs covered book transitions".into());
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
        imbalance_levels,
        evidence: CandidateEvidence::Warmup(WarmupEvidence {
            shape_covariance: fit.shape_covariance,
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
            fit_cpu_ns,
            fit_termination,
        }),
    };
    Ok(Scored {
        fitted_through_ns: fitted.fitted_through_ns,
        candidate,
        score: ProspectiveScore {
            comparison: Default::default(),
            filter,
            ordinal: last_run_serial,
            last_sampled_trade_ns: fitted.last_sampled_trade_ns,
            failure: None,
        },
    })
}
