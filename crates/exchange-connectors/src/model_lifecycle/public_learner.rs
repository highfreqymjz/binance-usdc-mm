//! Public market learning from committed public observations.
//!
//! Cold start: the accepted observations, held as far as the measured memory
//! allows, are fitted whole, and a law the fit identifies is published at
//! once: an identified model's statistical error calibrates and ranks, it is
//! not a qualification for ordinary quotes (final design §7). The published
//! law is then scored prospectively, every later observation predicted
//! before it is observed, against its Poisson reduction (no excitation, the
//! fitted rates). The prospective log-likelihood ratio of the two decides
//! by its sign alone (final closeout §6, Gneiting–Raftery): while the
//! reduction scores better the reduction is published in place of the
//! fitted law, while the recursive trainer keeps scoring and updating; once the
//! fitted law scores better the comparison ends and the window is released.
//! The law in force learns incrementally; the estimate is published again
//! when its Wald distance from that law, in the estimator's information
//! metric, exceeds its degrees of freedom: the moment estimate of a positive
//! between-estimate variance (`statistics::departure_identified`), below
//! which the law in force is the shrinkage estimate. No record count and no
//! confidence level paces any of it. None of these rules qualifies a law for
//! quoting (§7), and no comparison clears a law in force without a law to
//! publish in its place.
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
const CANDIDATE_VERSION: u32 = 36;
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
    /// Nothing else is configured: the public fit's decay floor is the
    /// observed receipt clock resolution, a measured quantity, never an
    /// operator-supplied execution timescale.
    pub fn validate(&self) -> Result<()> {
        Ok(())
    }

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

/// Identity of a learner's contract with its Trader: its checkpoints and its
/// WAL retention acknowledgement belong to exactly this policy and binding.
pub(crate) fn identity(policy: &PublicLearning, binding: &Binding) -> Result<String> {
    mm_core::joint::controller::fingerprint(&("public-market-learner-v16", policy, binding))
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
/// nested and decided by the data (`fitting::mark_edges_family`). The count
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

impl MarkBins {
    /// The bins of the fit of `runs`, from the bins in force: the
    /// prospective trades scored and accumulated, the count chosen, laid on
    /// the window's own nested bins.
    fn select(&self, runs: &[PublicRun], per_second: f64) -> Result<Self> {
        let trades: Vec<(u64, usize, i64)> = runs.iter().flat_map(|run| run.events.iter())
            .filter_map(|event| event.trade.map(|trade| (event.receive_ns, usize::from(trade.side < 0), trade.lots)))
            .filter(|(_, _, lots)| *lots >= 1)
            .collect();
        let quantities: Vec<i64> = trades.iter().map(|trade| trade.2).collect();
        let family = fitting::mark_edges_family(&quantities)?;
        let mut next = self.clone();
        let mut in_force = if self.edges.is_empty() { family.len() } else { self.edges.len() };
        if let Some(through) = self.scored_through_ns.filter(|_| !self.edges.is_empty()) {
            let (before, after): (Vec<&(u64, usize, i64)>, Vec<&(u64, usize, i64)>) = trades.iter().partition(|trade| trade.0 <= through);
            if !before.is_empty() && !after.is_empty() {
                let earlier = fitting::mark_edges_family(&before.iter().map(|trade| trade.2).collect::<Vec<_>>())?;
                let incumbent = in_force.clamp(1, earlier.len()) - 1;
                // Fit each competing partition only on the pre-score
                // trades. Reuse the split and keep only one competitor at
                // a time instead of a second quadratic table of mark laws.
                let mut quantities = [Vec::new(), Vec::new()];
                for trade in before {
                    quantities[trade.1].push(trade.2);
                }
                let laws = |edges: &[i64]| -> Result<_> {
                    Ok([fitting::mark_law(&quantities[0], edges)?, fitting::mark_law(&quantities[1], edges)?])
                };
                let current = laws(&earlier[incumbent])?;
                let score = |law: &mm_core::joint::hawkes::MarkLaw, quantity: i64| {
                    law.log_probability(&mm_core::joint::hawkes::Mark { quantity, offset: 0 })
                };
                let reference: Vec<_> = after.iter().map(|trade| score(&current[trade.1], trade.2)).collect();
                let mut differences = Vec::with_capacity(after.len());
                for (index, edges) in earlier.iter().enumerate().filter(|(index, _)| *index != incumbent) {
                    let channel_laws = laws(edges)?;
                    differences.clear();
                    differences.extend(after.iter().zip(&reference)
                        .map(|(trade, baseline)| (trade.0, score(&channel_laws[trade.1], trade.2) - baseline)));
                    if differences.iter().all(|(_, difference)| difference.is_finite()) {
                        let gain = next.gains.entry(index + 1).or_default();
                        for &(at_ns, difference) in &differences {
                            gain.add(at_ns, difference, per_second);
                        }
                    }
                }
                let leading = next.gains.iter().filter(|(_, gain)| gain.established())
                    .max_by(|a, b| a.1.sum.total_cmp(&b.1.sum)).map(|(count, _)| *count);
                if let Some(count) = leading {
                    in_force = count;
                    next.gains.clear();
                }
            }
        }
        next.edges = family[in_force.clamp(1, family.len()) - 1].clone();
        next.scored_through_ns = trades.iter().map(|trade| trade.0).max().max(self.scored_through_ns);
        Ok(next)
    }
}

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

#[cfg(test)]
mod evidence_tests {
    use super::CandidateEvidence;

    /// Poisson data: the cold start publishes after one fit, the trial in
    /// progress blocks nothing, and a refuted law leaves its Poisson
    /// reduction in force while the window is fitted again.
    #[test]
    fn cold_start_publishes_after_one_fit_and_a_refuted_law_leaves_its_poisson_reduction() {
        use crate::learning_window::{PublicEvent, PublicRun, PublicTradeMark};
        let policy = super::PublicLearning {
            time_origin_ns: 0,
        };
        // Exponential gaps at two events a second (a fixed LCG stream).
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut time = 0.0;
        let mut events = std::collections::VecDeque::new();
        for index in 0..400u64 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            let uniform = ((seed >> 11) as f64 + 0.5) / (1u64 << 53) as f64;
            time += -uniform.ln() / 2.0;
            let receive_ns = (time * 1e9) as u64;
            events.push_back(PublicEvent {
                end: receive_ns as f64 / 1e9,
                receive_ns,
                sampled_receive_ns: Some(receive_ns),
                core_trade_clock_rejected: false,
                trade: Some(PublicTradeMark {
                    native_sequence: index, event_ms: None, transaction_ms: None, price_atoms: 100,
                    side: if seed >> 63 == 0 { 1 } else { -1 }, lots: 1 + (seed >> 60 & 3) as i64,
                    normal_quantity_atoms: None,
                }),
                covariates: [0.0; mm_core::control::model::MARKET_COVARIATES],
            });
        }
        let mut state = super::PublicState::default();
        state.aggressors = events.iter().fold([0, 0], |[buys, sells], event| {
            let [buy, sell] = event.aggressor_counts();
            [buys + buy, sells + sell]
        });
        state.held = events.len();
        state.collected = events.len() as u64;
        state.runs.push_back(PublicRun {
            start: 0.0, start_covariates: Some([0.0; mm_core::control::model::MARKET_COVARIATES]), start_sampled_trade_ns: None, events: std::sync::Arc::new(events),
        });
        state.position = Some((10, [7; 32]));
        let job = state.start_fit(&policy, "contract", "SOLUSDC").expect("a fit is due");
        let caught_up = state.catch_up(job.run(&mut || {})).unwrap().expect("the fit identifies a law");
        state.adopt(caught_up.run(&mut || {})).unwrap();
        let published = state.incumbent().expect("published after one fit").clone();
        assert_eq!(state.parameter_publications, 1);
        assert!(!state.qualified);
        // The trial in progress blocks neither the law in force nor publication.
        assert!(!state.publish().unwrap());
        assert_eq!(state.incumbent().map(|law| &law.parameters_sha256), Some(&published.parameters_sha256));
        assert!(state.start_fit(&policy, "contract", "SOLUSDC").is_none());
        state.refute_trial("test".into()).unwrap();
        let reduced = state.incumbent().expect("the Poisson reduction stays in force");
        assert!(reduced.parameters.excitation.iter().flatten().flatten().all(|a| *a == 0.0));
        assert_eq!(reduced.trained_through, published.trained_through);
        assert!(state.trainer.is_none() && state.held > 0);
        state.collected += 1;
        assert!(state.start_fit(&policy, "contract", "SOLUSDC").is_some());
    }

    /// Under a law without excitation at constant rates the online
    /// likelihood is the Poisson reference's: their ratio is exactly zero.
    /// The first fit takes the finest bins, the tail at the largest
    /// observed quantity; a later one scores the trades after the first
    /// fit's scoring against the count in force and accumulates the gains.
    #[test]
    fn mark_bins_start_finest_and_accumulate_prospective_gains() {
        use crate::learning_window::{PublicEvent, PublicRun, PublicTradeMark};
        let event = |receive_ns: u64, lots: i64| PublicEvent {
            end: receive_ns as f64, receive_ns, sampled_receive_ns: Some(receive_ns), core_trade_clock_rejected: false,
            trade: Some(PublicTradeMark {
                native_sequence: receive_ns, event_ms: None, transaction_ms: None, price_atoms: 100,
                side: 1, lots, normal_quantity_atoms: None,
            }),
            covariates: [0.0; mm_core::control::model::MARKET_COVARIATES],
        };
        let run = |events: Vec<PublicEvent>| PublicRun {
            start: 0.0, start_covariates: None, start_sampled_trade_ns: None, events: std::sync::Arc::new(events.into()),
        };
        let first = super::MarkBins::default().select(&[run((1..=6).map(|i| event(i, [1, 2, 2, 3, 5, 1][i as usize - 1])).collect())], 0.0).unwrap();
        assert_eq!(first.edges, vec![2, 3, 5]);
        assert_eq!(first.scored_through_ns, Some(6));
        let second = first.select(&[run((1..=12).map(|i| event(i, [1, 2, 2, 3, 5, 1, 1, 1, 2, 1, 1, 2][i as usize - 1])).collect())], 0.0).unwrap();
        assert_eq!(second.scored_through_ns, Some(12));
        assert!(second.gains.values().all(|gain| gain.samples == 6) || second.edges != first.edges);
    }

    #[test]
    fn poisson_reference_equals_the_online_likelihood_of_a_poisson_law() {
        use mm_core::joint::{
            hawkes::{Channel, EventKind, MarkLaw, Parameters},
            online::OnlineFilter,
        };
        let channel = |kind| Channel {
            kind,
            cap: 2.0,
            weights: vec![0.3],
            mark_scale: 1.0,
            marks: MarkLaw { bins: vec![], tail_start: 1, tail_probability: 1.0, tail_success: 0.5, tail_offset: 0, fit_events: 2.0, fit_tail_events: 1.0 },
        };
        let law = Parameters {
            shared_direction: 0.,
            packet_sizes: vec![(1, 1)],
            beta: vec![1.0],
            excitation: vec![vec![vec![0.0], vec![0.0]], vec![vec![0.0], vec![0.0]]],
            channels: vec![channel(EventKind::ConsumeAsk), channel(EventKind::ConsumeBid)],
        };
        let rates = law.baseline(&[1.0]).unwrap();
        let mut filter = OnlineFilter::new(&law, "test").unwrap();
        filter.observe(&law, 0.0, &[], Some(&[]), 1).unwrap();
        for (index, events) in [vec![(0, 1)], vec![], vec![(1, 3), (1, 3)], vec![(0, 2), (1, 1)]].iter().enumerate() {
            filter.observe(&law, 0.5 * (index + 1) as f64, events, None, index as u64 + 2).unwrap();
        }
        let online = filter.stats.log_likelihood();
        let reference = super::poisson_log_likelihood(&filter.stats, &rates).unwrap();
        assert!((online - reference).abs() < 1e-12, "{online} {reference}");
        assert!(super::poisson_log_likelihood(&filter.stats, &[0.0, 1.0]).is_none());
    }

    #[test]
    fn reads_fractional_fields_from_tagged_checkpoint() -> serde_json::Result<()> {
        let input = r#"{"method":"Warmup","window_sha256":"window","window_records":42,"window_ns":100,"window_evicted_records":3,"plan_sha256":"plan","time_resolution":1e-9,"train_events":35,"train_packets":29,"poisson_rates":[0.20497412345678934,0.125],"note":"fixture","mark_bins":{"edges":[2,3,5],"gains":{},"scored_through_ns":null},"fit_evaluations":17,"fit_cpu_ns":null,"fit_termination":"Converged"}"#;
        let evidence: CandidateEvidence = serde_json::from_reader(input.as_bytes())?;
        let CandidateEvidence::Warmup(payload) = &evidence else {
            panic!("expected warmup evidence");
        };
        assert_eq!(payload.poisson_rates[0], 0.20497412345678934);
        assert_eq!(payload.time_resolution, 1e-9);
        let encoded = serde_json::to_vec(&evidence)?;
        let wire: serde_json::Value = serde_json::from_slice(&encoded)?;
        assert_eq!(wire["method"], "Warmup");
        assert_eq!(wire["train_packets"], 29);
        let mut incomplete = wire;
        incomplete.as_object_mut().unwrap().remove("train_packets").unwrap();
        assert!(serde_json::from_value::<CandidateEvidence>(incomplete).is_err());
        let CandidateEvidence::Warmup(restored) = serde_json::from_slice(&encoded)? else {
            panic!("expected round-tripped warmup evidence");
        };
        assert_eq!(restored.poisson_rates[0].to_bits(), payload.poisson_rates[0].to_bits());
        Ok(())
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

/// The Poisson reduction of a warmup law: no excitation, each channel's
/// baseline the fitted window's constant rate (cap·σ(w₀) = r, the covariate
/// weights 0), the same marks and the same training evidence.
fn poisson_reduction(fitted: &MarketCandidate) -> Result<MarketCandidate> {
    let CandidateEvidence::Warmup(warmup) = &fitted.evidence else {
        return Err("only a warmup law has a Poisson reduction".into());
    };
    let mut parameters = fitted.parameters.clone();
    parameters.excitation.iter_mut().flatten().flatten().for_each(|coefficient| *coefficient = 0.0);
    if warmup.poisson_rates.len() != parameters.channels.len() {
        return Err("Poisson reduction lacks a rate per channel".into());
    }
    // The cap is fitted jointly with the excitation (#877), so nothing bounds
    // it below the window's constant rate r: the reduction sets its own cap
    // 2r with every weight 0, cap·σ(0) = 2r·½ = r exactly in binary floating
    // point, independent of the fitted cap.
    for (channel, &rate) in parameters.channels.iter_mut().zip(&warmup.poisson_rates) {
        if !(rate.is_finite() && rate > 0.0 && (2.0 * rate).is_finite()) {
            return Err("Poisson reduction rate is not a positive finite rate".into());
        }
        if channel.weights.is_empty() {
            return Err("Poisson reduction lacks a baseline intercept".into());
        }
        channel.cap = 2.0 * rate;
        channel.weights.iter_mut().for_each(|weight| *weight = 0.0);
    }
    parameters.validate(0.0, 10000)?;
    Ok(MarketCandidate {
        parameters_sha256: fingerprint(&parameters)?,
        parameters,
        ..fitted.clone()
    })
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
        if let Some(parameters) = learned.as_deref_mut()
            && let Err(reason) = self
                .filter
                .collect_learning_events(parameters, time, events)
        {
            self.failure = Some(reason);
            return;
        }
        // The current batch is still pending. Only completed earlier
        // intervals can change the parameters used to score it.
        if let Err(reason) = self.filter.observe(
            learned.as_deref().unwrap_or(law),
            time,
            events,
            Some(&record.covariates),
            watermark,
        ) {
            self.failure = Some(reason);
        }
    }

}

/// Published law and qualification.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Incumbent {
    candidate: MarketCandidate,
    /// The last receipt used to select an untrained Poisson reduction.
    reduction_receipt_ns: Option<u64>,
    reduction_exposure_seconds: Option<f64>,
}

/// One operation a trainer adopted later must still apply, in WAL order:
/// what the trainer would have seen had it existed when the record came.
#[derive(Clone)]
enum DeferredScore {
    Observe { event: PublicEvent, ordinal: u64, sequence: u64 },
    Interrupt,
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
    runs: std::collections::VecDeque<PublicRun>,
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
    incumbent: Option<Incumbent>,
    /// The warmup law fixes the observation basis for the adaptive trainer.
    trainer: Option<(Scored, Parameters)>,
    /// The prospective trial of the fitted law reached its upper bound: the
    /// window is released and no refit follows.
    qualified: bool,
    /// A fit and its catch-up read one immutable cut. Only the trainer
    /// depends on the result. The gate, service and Mark statistics advance
    /// once, on this state, independent of whether that fit succeeds.
    #[serde(skip)]
    deferred: Vec<DeferredScore>,
    #[serde(skip)]
    adopting: bool,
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

/// What the operator reads (`public-learner.json`).
#[derive(Serialize)]
pub(super) struct Recovery {
    pub(super) checkpoint_loaded: bool,
    pub(super) wal_sequence: Option<u64>,
    pub(super) window_records: usize,
    pub(super) incumbent_parameters_sha256: Option<String>,
}

/// A warmup fit for the background solver.
pub(super) struct FitJob {
    policy: PublicLearning,
    contract: String,
    instrument: String,
    runs: Vec<PublicRun>,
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
    deadline: Option<std::time::Instant>,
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
            self.deadline, between,
        )
    }
}

/// A fitted trainer and the operations deferred from its cut until it was
/// returned: replayed on the learning thread, not on the event thread.
pub(super) struct CatchUp {
    trainer: Scored,
    learned: Parameters,
    operations: Vec<DeferredScore>,
}

impl CatchUp {
    /// `between` runs between replayed operations, as in `FitJob::run`.
    pub(super) fn run(self, between: &mut dyn FnMut()) -> Result<(Scored, Parameters)> {
        let Self { mut trainer, mut learned, operations } = self;
        let parameters = trainer.candidate.parameters.clone();
        replay_deferred(&mut trainer, &parameters, &mut learned, operations, between)?;
        Ok((trainer, learned))
    }
}

/// Apply deferred operations to a trainer, in WAL order: what it would have
/// seen had it existed when each record came.
fn replay_deferred(
    trainer: &mut Scored, parameters: &Parameters, learned: &mut Parameters, operations: Vec<DeferredScore>,
    between: &mut dyn FnMut(),
) -> Result<()> {
    for operation in operations {
        between();
        // Real observations: wait only while memory is short or the host is
        // not observed, never for CPU, so the deferred records the
        // observation thread keeps adding for this trainer stay bounded by
        // the time the replay itself takes.
        super::background::wait_for_replay();
        match operation {
            DeferredScore::Observe { event, ordinal, sequence } => trainer.score.observe(
                parameters, &event, ordinal, sequence, Some(learned),
            ),
            DeferredScore::Interrupt => trainer.score.interrupt(Some(learned)),
        }
        if let Some(reason) = &trainer.score.failure {
            return Err(reason.clone());
        }
    }
    Ok(())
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
    /// While the fitted law is on trial: its prospective log-likelihood
    /// ratio against its Poisson reduction and the bound that ends the trial
    /// either way (replaced below, released above); the law serves
    /// meanwhile. A model-comparison heuristic, not an anytime-valid test.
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
    fn interrupt_scores(&mut self) -> Result<()> {
        if self.adopting {
            self.deferred.push(DeferredScore::Interrupt);
            return Ok(());
        }
        if let Some((trainer, learned)) = &mut self.trainer {
            trainer.score.interrupt(Some(learned));
            if let Some(reason) = &trainer.score.failure {
                return Err(reason.clone());
            }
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
                    self.runs.push_back(PublicRun {
                        start: piece.start,
                        start_covariates: None,
                        start_sampled_trade_ns: None,
                        events: Default::default(),
                    });
                }
            }
            // A qualified trainer released its window. Loss of support
            // can restart collection inside a still continuous market run.
            // The first new receipt is the left boundary, never exposure
            // from the discarded prefix.
            if windowing && self.runs.is_empty() {
                self.runs.push_back(PublicRun {
                    start: piece.event.end,
                    start_covariates: None,
                    start_sampled_trade_ns: None,
                    events: Default::default(),
                });
            }
            // The level count's prospective evidence, on the Learner's
            // thread, before the trainer takes the record
            // (`depth_levels::DepthLevels`).
            if !piece.continues {
                self.depth_levels.interrupt();
            }
            if let Some((trainer, _)) = &self.trainer {
                let parameters = &trainer.candidate.parameters;
                let channel = piece.event.trade.map(|trade| trade.hawkes_kind()).transpose()?
                    .and_then(|kind| parameters.channels.iter().position(|channel| channel.kind == kind));
                let stats = &trainer.score.filter.stats;
                let forgetting = stats.estimator.as_ref().map_or(0.0, |estimator| estimator.forgetting.rate);
                let switched = self.depth_levels.observe(
                    piece.event.end, piece.event.receive_ns, &piece.imbalances, channel,
                    parameters, stats.memory.as_ref(), &stats.features, forgetting,
                )?;
                if let Some(levels) = switched {
                    // The new count's covariate enters through a new window
                    // and a full fit, which estimates the excitation with it;
                    // the law in force stays published until then.
                    let gate = self.gate.as_mut().ok_or("public gate was not opened")?;
                    gate.set_levels(levels)?;
                    gate.end("depth_levels_changed");
                    self.mark_discount = Some(forgetting);
                    self.trainer = None;
                    self.qualified = false;
                    self.runs.clear();
                    self.refit_at = 0;
                    self.held = 0;
                    self.aggressors = [0; 2];
                    self.last_decision = Some(format!(
                        "depth imbalance levels {levels} came in force on prospective evidence; a new window collects for its fit",
                    ));
                    return Ok(());
                }
            }
            let event = piece.event;
            self.collected = self.collected.saturating_add(1);
            let ordinal = self.run_serial;
            if self.adopting {
                self.deferred.push(DeferredScore::Observe {
                    event: event.clone(), ordinal, sequence: batch.record_sequence,
                });
            } else if let Some((trainer, learned)) = &mut self.trainer {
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
            if windowing {
                // Under a memory shortage the window does not grow: the
                // oldest record leaves for this one.
                let bound = matches!(
                    super::resource_pressure::host_shortage(),
                    Some(super::background::Shortage::Memory | super::background::Shortage::Unobserved)
                ).then_some(self.held);
                let run = self
                    .runs
                    .back_mut()
                    .ok_or("public window has no open run")?;
                self.held += 1;
                for (count, observed) in self.aggressors.iter_mut().zip(event.aggressor_counts()) {
                    *count += observed;
                }
                Arc::make_mut(&mut run.events).push_back(event);
                if let Some(bound) = bound {
                    self.evict_beyond(bound);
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
        let forgetting_rate = self.checkpoint_candidates().find_map(|(_, filter)| {
            filter?.stats.estimator.as_ref().map(|estimator| estimator.forgetting.rate)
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
        Ok(())
    }

    /// The oldest window records leave until `bound` remain. What remains of
    /// their run begins where the last one that left ended, as a sequence
    /// observed from there.
    fn evict_beyond(&mut self, bound: usize) {
        while self.held > bound {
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
                    self.window_evicted += 1;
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
        _policy: &PublicLearning,
        spec: &crate::learning_window::Spec,
        sequence: u64,
        hash: [u8; 32],
        before: &Arc<State>,
        event: &Event,
        after: &Arc<State>,
    ) -> Result<()> {
        self.position = Some((sequence, hash));
        let coverage_break = match event {
            Event::Restart => Some("canonical_restart"),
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
            && let Some(batch) = LearningReceipt::from_history(before, frame, *applied_ns, after, sequence)?
        {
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
        self.incumbent.as_ref().map(|incumbent| &incumbent.candidate)
    }

    /// Review time of the public law: the most recent *scored* public
    /// observation plus the discounted exposure ∫exp(−k·age) over the
    /// observed span. It is an amount-of-evidence proxy that says when the
    /// law must be re-read, not a proven period over which its forecast
    /// holds; it is not the release applicability H nor any solve budget
    /// (`ControlSolver::solve`). A fresh WAL/account cut cannot roll it.
    pub(super) fn review_at_ns(&self, now_ns: u64) -> Option<u64> {
        let candidate = self.incumbent()?;
        let (at, span) = match &self.trainer {
            Some((seed, _)) => {
                let stats = &seed.score.filter.stats;
                if seed.score.failure.is_some() || stats.unsupported_events > 0 ||
                    !stats.log_likelihood().is_finite() { return None; }
                if seed.score.ordinal.is_none() { return None; }
                // The first fit can collect market stays while on trial.
                // It is due for review immediately at its own observation
                // cut. This adds neither forward evidence nor qualification.
                if !stats.channels.iter().any(|channel| channel.events > 0)
                    || seed.score.filter.completed_learning_exposure().is_none()
                {
                    return (!self.qualified && candidate.prospective.is_none()
                        && candidate.parameters_sha256 == seed.candidate.parameters_sha256
                        && seed.fitted_through_ns <= now_ns)
                        .then_some(seed.fitted_through_ns);
                }
                if !(stats.exposure_seconds.is_finite() && stats.exposure_seconds > 0.0) { return None; }
                let observed = stats.time.filter(|time| time.is_finite() && *time >= 0.0)?;
                let at = candidate.time_origin_ns.checked_add((observed * 1e9).round() as u64)?;
                // Only accepted, closed intervals support renewal. The
                // current packet and rejected steps are still in the score.
                let span = seed.score.filter.completed_learning_exposure()?;
                let rate = stats.estimator.as_ref().map_or(0.0, |e| e.forgetting.rate);
                let effective = if rate > 0.0 { -(-rate * span).exp_m1() / rate } else { span };
                (at, effective)
            }
            // A later account cut or an unscored replacement window
            // cannot move the reduction's original selection receipt.
            None => {
                let incumbent = self.incumbent.as_ref()?;
                (incumbent.reduction_receipt_ns?, incumbent.reduction_exposure_seconds?)
            }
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
        self.adopting
    }

    /// A copy bound to its Core cut, without background work in flight,
    /// for the checkpoint written with the Core checkpoint at that cut.
    pub(super) fn committed_at(&self, cut: CoreWatermark) -> Result<Self> {
        let mut committed = self.clone();
        committed.adopting = false;
        committed.deferred.clear();
        committed.official_mark = self.official_mark.committed_at(cut)?;
        Ok(committed)
    }

    /// The warmup fit, when no fitted law is on trial or qualified, none is
    /// running, and the window holds a record the last fit did not read.
    /// The observations from its cut on are kept for the trainer it may seed.
    pub(super) fn start_fit(&mut self, policy: &PublicLearning, contract: &str, instrument: &str) -> Option<FitJob> {
        // The fit's own necessary condition: it identifies no law with fewer
        // than two events of each aggressor channel.
        let [buys, sells] = self.aggressors;
        if self.qualified
            || self.trainer.is_some()
            || self.adopting
            || self.collected == self.fitted_at
            || self.collected < self.refit_at
            || buys < 2
            || sells < 2
        {
            return None;
        }
        let (sequence, hash) = self.position?;
        let runs = self.window();
        let last_run_serial = self
            .runs
            .back()
            .filter(|run| {
                !run.events.is_empty() && self.gate.as_ref().is_some_and(Assembler::has_open_run)
            })
            .map(|_| self.run_serial);
        let cut = CoreWatermark { sequence, chain_hash: mm_core::journal::hex(&hash) };
        let receipts = || runs.iter().flat_map(|run| run.events.iter().map(|event| event.receive_ns));
        let window_ns = receipts().max().zip(receipts().min()).map_or(0, |(last, first)| last.saturating_sub(first));
        // The window the fit reads: the next fit waits for a later record.
        self.fitted_at = self.collected;
        self.fit_read = runs.iter().map(|run| run.events.len() as u64).sum();
        self.fits_started += 1;
        self.adopting = true;
        self.deferred.clear();
        Some(FitJob {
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

    /// The outcome of the background warmup fit. A fitted law is returned
    /// with the operations deferred since the fit's cut, for the learning
    /// thread to replay (`CatchUp::run`); the event thread keeps deferring
    /// the later ones and replays only those at `adopt`. A refused fit
    /// drops the adoption state here.
    pub(super) fn catch_up(&mut self, outcome: Result<Scored>) -> Result<Option<CatchUp>> {
        match outcome {
            Ok(mut trainer) => {
                if !self.adopting {
                    return Err("public fit result lacks its adoption state".into());
                }
                let learned = trainer.candidate.parameters.clone();
                trainer.score.filter.enable_learning(&learned);
                Ok(Some(CatchUp { trainer, learned, operations: std::mem::take(&mut self.deferred) }))
            }
            Err(reason) => {
                self.adopting = false;
                self.deferred.clear();
                self.refit_at = self.fitted_at.saturating_add(self.fit_read.max(1));
                self.fits_refused += 1;
                self.last_refusal = Some(reason);
                Ok(None)
            }
        }
    }

    /// A fitted trainer caught up through the operations `catch_up` handed
    /// out: the rest are replayed here, in WAL order. The fitted law is
    /// published and goes on prospective trial (`publish`); the window stays
    /// until the trial ends.
    pub(super) fn adopt(&mut self, caught_up: Result<(Scored, Parameters)>) -> Result<()> {
        if !std::mem::take(&mut self.adopting) {
            return Err("public fit result lacks its adoption state".into());
        }
        let deferred = std::mem::take(&mut self.deferred);
        let (mut trainer, mut learned) = caught_up?;
        let candidate = trainer.candidate.clone();
        // The last deferred operations, on the host thread: nothing waits
        // on the learning thread here.
        replay_deferred(&mut trainer, &candidate.parameters, &mut learned, deferred, &mut || {})?;
        self.last_decision = Some(format!(
            "published warmup law {} fitted through record {}; its prospective trial runs",
            candidate.parameters_sha256, candidate.trained_through.sequence
        ));
        if let CandidateEvidence::Warmup(warmup) = &candidate.evidence {
            self.mark_bins = warmup.mark_bins.clone();
        }
        self.incumbent = Some(Incumbent { candidate, reduction_receipt_ns: None, reduction_exposure_seconds: None });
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
    /// Trial (until it ends): the log-likelihood ratio of the trainer's
    /// predictions against the Poisson reduction of its fit, on every
    /// observation after the fit's cut, each predicted before it is
    /// observed and scored once on the same batch likelihood. While the
    /// reduction leads it serves, but the trainer still learns. Only a
    /// support failure or evidence against the reduced rates calls for
    /// another fit. A winning trainer releases the window.
    ///
    /// Learning: the learned estimate replaces the law in force when its
    /// Wald distance from it in the estimator's information metric exceeds
    /// its degrees of freedom (`ProjectedNaturalGradient::information_distance`,
    /// `statistics::departure_identified`): the moment estimate of a
    /// positive between-estimate variance; at or below it the law in force
    /// is the shrinkage estimate.
    pub(super) fn publish(&mut self) -> Result<bool> {
        let (Some((seed, _)), Some((sequence, hash))) = (&self.trainer, &self.position) else {
            return Ok(false);
        };
        let cut = CoreWatermark { sequence: *sequence, chain_hash: mm_core::journal::hex(hash) };
        if self.qualified && seed.score.filter.stats.unsupported_events != 0 {
            // This cumulative score cannot recover by appending events.
            // Start a new fit from subsequent covered public observations.
            self.mark_discount = seed.score.filter.stats.estimator.as_ref().map(|e| e.forgetting.rate);
            self.trainer = None;
            self.incumbent = None;
            self.qualified = false;
            self.last_refusal = Some("qualified public law lost event support; refitting".into());
            return Ok(true);
        }
        if !self.qualified && seed.score.filter.stats.unsupported_events != 0 {
            let reason = format!("warmup law {} gave a later observation no likelihood", seed.candidate.parameters_sha256);
            return self.refute_trial(reason).map(|()| true);
        }
        let prospective = self.prospective_evidence(&cut)?;
        let mut newly_qualified = false;
        if !self.qualified && let Some(evidence) = &prospective {
            let ratio = evidence.log_likelihood - evidence.poisson_log_likelihood;
            let reduced = self.incumbent.as_ref().is_some_and(|law| law.reduction_exposure_seconds.is_some());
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
                    return Err("invalid reduced public rate comparison".into());
                }
                if departure_identified(score, stats.channels.len()) {
                    let reason = format!("prospective rate departure from the leading Poisson reduction ({score:e}); refitting");
                    return self.refute_trial(reason).map(|()| true);
                }
                if reduced {
                    return Ok(false);
                }
                let mut candidate = poisson_reduction(&seed.candidate)?;
                candidate.trained_through = cut;
                self.last_decision = Some(format!(
                    "Poisson reduction leads ({ratio:e}); retaining recursive trainer and prospective scores",
                ));
                self.incumbent = Some(Incumbent {
                    candidate,
                    reduction_exposure_seconds: Some(exposure),
                    reduction_receipt_ns: self.runs.back().and_then(|run| run.events.back()).map(|e| e.receive_ns),
                });
                self.parameter_publications += 1;
                return Ok(true);
            }
            if ratio == 0.0 && reduced {
                return Ok(false);
            }
            if ratio > 0.0 {
                newly_qualified = true;
                self.qualified = true;
                self.runs.clear();
                self.held = 0;
                self.aggressors = [0; 2];
                self.last_decision = Some(format!(
                    "warmup law {} predicted later observations better than its Poisson reduction (prospective log-likelihood ratio {ratio:e}); window released",
                    seed.candidate.parameters_sha256,
                ));
                if reduced {
                    // The reduction has a different cap. Restore the
                    // trainer basis before any Wald comparison, binding
                    // model selection to the later scoring cut.
                    let mut candidate = seed.candidate.clone();
                    candidate.trained_through = cut;
                    candidate.prospective = prospective;
                    self.incumbent = Some(Incumbent {
                        candidate, reduction_receipt_ns: None, reduction_exposure_seconds: None,
                    });
                    self.parameter_publications += 1;
                    return Ok(true);
                }
            }
        }
        // A positive prospective comparison belongs to the public law
        // even if its parameter displacement is too small for a Wald
        // update. Preserve the fitted parameters and their training data.
        // A simultaneous adaptive publication carries this same evidence.
        let Some((seed, learned)) = &self.trainer else { return Ok(false) };
        let Some(incumbent) = &mut self.incumbent else { return Ok(false) };
        let update = seed.score.filter.stats.estimator.as_ref()
            .zip(seed.score.filter.completed_learning_exposure());
        let departure = match update {
            Some((estimator, _)) => {
                let (distance, degrees) = estimator.information_distance(learned, &incumbent.candidate.parameters)?;
                departure_identified(distance, degrees).then_some((distance, degrees))
            }
            None => None,
        };
        let Some(((estimator, exposure_seconds), (distance, degrees))) = update.zip(departure) else {
            if newly_qualified {
                incumbent.candidate.trained_through = cut;
                incumbent.candidate.prospective = prospective;
                self.parameter_publications += 1;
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
            prospective,
        };
        self.last_decision = Some(format!(
            "published adaptive law {}: Wald distance {distance:e} from the law in force on {degrees} degrees of freedom",
            candidate.parameters_sha256,
        ));
        self.incumbent = Some(Incumbent { candidate, reduction_receipt_ns: None, reduction_exposure_seconds: None });
        self.parameter_publications += 1;
        Ok(true)
    }

    /// The fitted law on trial is refuted: its Poisson reduction is published
    /// in its place, so quoting never waits, and the next fit reads the
    /// window held by then and seeds a new online estimator.
    fn refute_trial(&mut self, reason: String) -> Result<()> {
        let (seed, _) = self.trainer.take().ok_or("public trial without a trainer")?;
        self.mark_discount = seed.score.filter.stats.estimator.as_ref().map(|e| e.forgetting.rate);
        let mut reduced = poisson_reduction(&seed.candidate)?;
        // Selection used the trial observations, not just the original fit.
        let (sequence, hash) = self.position.ok_or("Poisson selection lacks a committed cut")?;
        reduced.trained_through = CoreWatermark { sequence, chain_hash: mm_core::journal::hex(&hash) };
        self.last_decision = Some(format!("published Poisson reduction {} of the refuted warmup law", reduced.parameters_sha256));
        self.incumbent = Some(Incumbent {
            candidate: reduced,
            reduction_exposure_seconds: Some(seed.score.filter.stats.exposure_seconds)
                .filter(|seconds| seconds.is_finite() && *seconds > 0.0),
            reduction_receipt_ns: self.runs.back().and_then(|run| run.events.back()).map(|e| e.receive_ns),
        });
        self.parameter_publications += 1;
        self.fits_refused += 1;
        self.last_refusal = Some(reason);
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
    /// Check restored statistics at the Core cut they were saved at and give
    /// back what their encoding does not carry.
    pub(super) fn resume_at(
        mut self,
        cut: (u64, [u8; 32]),
        contract: &str,
        instrument: &str,
        time_origin_ns: u64,
        lot: i64,
    ) -> Result<(Self, Recovery)> {
        let current = &mut self;
        let (sequence, position_hash) = cut;
        current.official_mark.check_restored(sequence)?;
        if current.mark_discount.is_some_and(|rate| !(rate.is_finite() && rate >= 0.0)) {
            return Err("invalid mark-bin forgetting rate".into());
        }
        current.position = Some((sequence, position_hash));
        if let Some(gate) = &mut current.gate {
            gate.restore_public_gate()?;
        }
        if current.qualified && !current.runs.is_empty() {
            return Err("qualified public learner retained a warmup window".into());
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
        {
            let sequence = &sequence;
            let position_hash = &position_hash;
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
                let features = mm_core::control::model::MarketFeature::law(candidate.imbalance_levels);
                if candidate.version != CANDIDATE_VERSION
                    || candidate.parameters.channels.iter().any(|channel| channel.weights.len() != features.len())
                {
                    return Err("unsupported public candidate version".into());
                }
                if let CandidateEvidence::Warmup(WarmupEvidence {
                    window_sha256,
                    window_records,
                    plan_sha256,
                    time_resolution,
                    train_events,
                    train_packets,
                    poisson_rates,
                    ..
                }) = &candidate.evidence
                    && (mm_core::journal::parse_hex(window_sha256).is_none()
                        || mm_core::journal::parse_hex(plan_sha256).is_none()
                        || *window_records == 0
                        || !time_resolution.is_finite()
                        || *time_resolution <= 0.0
                        || *train_events == 0
                        || *train_packets == 0 || train_packets > train_events
                        || candidate.parameters.packet_totals()? != (*train_packets as u64, *train_events as u64)
                        || poisson_rates.len() != candidate.parameters.channels.len()
                        || poisson_rates.iter().any(|rate| !rate.is_finite() || *rate <= 0.0))
                {
                    return Err("invalid warmup public candidate evidence".into());
                }
                if let CandidateEvidence::Online(OnlineEvidence {
                    seed_parameters_sha256,
                    seed_parameters,
                    seed_cut,
                    updates,
                    exposure_seconds,
                }) = &candidate.evidence
                {
                    seed_parameters.validate(0.0, 10000)?;
                    if *seed_parameters_sha256
                        != mm_core::joint::controller::fingerprint(seed_parameters)?
                        || seed_parameters.shared_direction != candidate.parameters.shared_direction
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
                if let Some(evidence) = &candidate.prospective
                    && (evidence.scored_through != candidate.trained_through
                        || !evidence.log_likelihood.is_finite()
                        || !evidence.poisson_log_likelihood.is_finite()
                        || !evidence.exposure_seconds.is_finite()
                        || evidence.exposure_seconds <= 0.0
                        || evidence.events == 0)
                {
                    return Err("invalid adaptive public scoring evidence".into());
                }
                if let Some(filter) = filter {
                    filter.validate_checkpoint(&candidate.parameters, ONLINE_CLOCK, *sequence)?;
                }
            }
            if let Some((seed, learned)) = &current.trainer {
                learned.validate(0.0, 10000)?;
                seed.poisson_rates()?;
                let base = &seed.candidate.parameters;
                if seed.fitted_through_ns <= time_origin_ns
                    || mm_core::control::model::model_time(time_origin_ns, seed.fitted_through_ns).is_err()
                    || seed.score.filter.stats.estimator.is_none()
                    || learned.shared_direction != base.shared_direction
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
            } else if current.qualified {
                return Err("public learner checkpoint lacks incremental trainer".into());
            }
        }
        let recovery = Recovery {
            checkpoint_loaded: true,
            wal_sequence: current.position.as_ref().map(|p| p.0),
            window_records: current.held,
            incumbent_parameters_sha256: current
                .incumbent
                .as_ref()
                .map(|s| s.candidate.parameters_sha256.clone()),
        };
        Ok((self, recovery))
    }
    /// The operator status, encoded on the event thread; the background
    /// thread writes it.
    pub(super) fn status(&self, contract: &str, recovery: &Recovery) -> Result<Vec<u8>> {
        let fit_running = self.fit_running();
        let trial_log_likelihood_ratio = self.trainer.as_ref()
            .filter(|_| !self.qualified)
            .and_then(|(trainer, _)| {
                let stats = &trainer.score.filter.stats;
                let poisson = poisson_log_likelihood(stats, trainer.poisson_rates().ok()?)?;
                Some(stats.log_likelihood() - poisson)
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
        serde_json::to_vec(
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
                recovery,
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
                last_refusal: &self.last_refusal,
                last_decision: &self.last_decision,
                candidate: self
                    .incumbent
                    .as_ref()
                    .map(|incumbent| &incumbent.candidate),
                trial_log_likelihood_ratio,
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
        ).map_err(|error| error.to_string())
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
        execution_latency_seconds,
    })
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
    runs: &[crate::learning_window::PublicRun],
    last_run_open: bool,
    trade_lots: &[i64],
    execution_latency_seconds: Option<f64>,
    deadline: Option<std::time::Instant>,
    between: &mut dyn FnMut(),
) -> Result<PublicMarketFit> {
    let plan = aggressor_hawkes_plan(trade_lots, execution_latency_seconds)?;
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
        execution_latency: plan.execution_latency_seconds.unwrap_or(time_resolution),
    };
    // The fit stands still between objective evaluations while the event
    // thread has a backlog.
    // It ends at its time budget, or when the host refuses memory, at its
    // best point.
    let mut stop = || {
        use mm_core::joint::numeric::Termination;
        between();
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Some(Termination::Deadline);
        }
        super::resource_pressure::host_shortage().filter(|cause| !cause.is_cpu()).map(|_| Termination::ResourceRefused)
    };
    let fit = fitting::fit_hawkes_batches(&request, &endpoints, super::background::yield_to_foreground, &mut stop)?;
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
    runs: Vec<PublicRun>,
    window_evicted_records: u64,
    cut: CoreWatermark,
    last_run_serial: Option<u64>,
    mark_bins: &MarkBins,
    mark_forgetting_per_second: f64,
    imbalance_levels: usize,
    deadline: Option<std::time::Instant>,
    between: &mut dyn FnMut(),
) -> Result<Scored> {
    let window_records = runs.iter().map(|run| run.events.len() as u64).sum();
    let receipts = || runs.iter().flat_map(|run| run.events.iter().map(|event| event.receive_ns));
    let window_ns = receipts().max().zip(receipts().min()).map_or(0, |(last, first)| last.saturating_sub(first));
    let window_sha256 =
        mm_core::joint::controller::fingerprint(&(WINDOW_FORMAT, policy.time_origin_ns, &runs))?;
    let mark_bins = mark_bins.select(&runs, mark_forgetting_per_second)?;
    let cpu_started = super::resource_pressure::thread_cpu_ns();
    let fitted = fit_public_market(
        &runs,
        last_run_serial.is_some(),
        &mark_bins.edges,
        None,
        deadline,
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
    let candidate = MarketCandidate {
        version: CANDIDATE_VERSION,
        instrument: instrument.into(),
        learner_contract: contract.into(),
        time_origin_ns: policy.time_origin_ns,
        parameters_sha256: mm_core::joint::controller::fingerprint(&parameters)?,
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
    let filter = match fitted.seed {
        Some((memory, covariates)) => OnlineFilter::from_observed_state(
            &candidate.parameters,
            ONLINE_CLOCK,
            memory,
            &covariates,
            0,
        )?,
        None => OnlineFilter::new(&candidate.parameters, ONLINE_CLOCK)?,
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
