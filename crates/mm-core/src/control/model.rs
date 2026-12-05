//! The released model: the public market law, the own-execution law and the
//! market support they were calibrated on. A model is data the Learner
//! publishes and the Trader installs; it authorizes no send by itself.
use super::interval::Interval;
use crate::Result;
use crate::joint::hawkes::{EventKind, Memory, Parameters};
use serde::{Deserialize, Serialize};

/// Format of [`Model`].
pub const MODEL_SCHEMA_VERSION: u32 = 42;

/// Minimum resting age certified by the timed Post outcome.

/// A committed Core WAL cut: the sequence and the chain hash at it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Watermark {
    pub sequence: u64,
    pub chain_sha256: String,
}
impl Watermark {
    /// Compare cuts already established to belong to the same WAL.
    pub fn covers(&self, evidence: &Self) -> bool {
        self.sequence > evidence.sequence || self == evidence
    }

    pub fn validate(&self) -> Result<()> {
        if self.sequence == 0 || crate::journal::parse_hex(&self.chain_sha256).is_none() {
            return Err("watermark lacks a valid Core WAL sequence or chain hash".into());
        }
        Ok(())
    }
}

pub(crate) fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A baseline covariate of the queue-reactive Hawkes law, in the order the
/// fitted `Channel::weights` multiply them. The first is the intercept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarketFeature {
    Intercept,
    /// Signed depth imbalance of the canonical book over `levels` price
    /// levels per side, without own orders: (bid − ask) / (bid + ask).
    DepthImbalance { levels: usize },
    ReferenceImbalance,
    DisabledReference,
}

/// Prospective evidence of the market law on real observations after it was
/// frozen, as the public Learner scored it against its reference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketQualification {
    pub events: u64,
    pub exposure_seconds: f64,
    /// Likelihood of the sequence of predictable online parameters.
    pub log_likelihood: f64,
    pub scored_through: Watermark,
}

/// A confidence bound on omitted prehistory, on the model's receipt clock.
/// Each entry bounds every source channel for that decay under the declared
/// stationary subcritical Hawkes assumption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryResidualMethod {
    StationarySubcriticalHawkesMarkov,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryInitializationBound {
    pub evidence_sha256: String,
    /// Parameter identity used for the stationary process dominating the
    /// omitted prehistory. A reused bound keeps its original assumption.
    pub assumption_parameters_sha256: String,
    pub through: Watermark,
    pub formed_from_ns: u64,
    pub formed_through_ns: u64,
    pub upper_by_decay: Vec<f64>,
    /// Joint coverage confidence for the residual coordinates under `method`.
    pub confidence: f64,
    pub method: MemoryResidualMethod,
}
impl MemoryInitializationBound {
    pub fn validate(&self) -> Result<()> {
        self.through.validate()?;
        if !is_sha256(&self.evidence_sha256)
            || !is_sha256(&self.assumption_parameters_sha256)
            || self.formed_from_ns > self.formed_through_ns
            || self.upper_by_decay.is_empty()
            || self.upper_by_decay.iter().any(|bound| !bound.is_finite() || *bound < 0.0)
            || !self.confidence.is_finite()
            || !(0.0..1.0).contains(&self.confidence)
        {
            return Err("invalid initial market memory bound evidence".into());
        }
        let expected = crate::joint::controller::fingerprint(&(
            "memory-residual-bound-v3",
            self.method,
            &self.assumption_parameters_sha256,
            &self.through,
            self.formed_from_ns,
            self.formed_through_ns,
            self.confidence,
            &self.upper_by_decay,
        ))?;
        if expected != self.evidence_sha256 {
            return Err("initial market memory bound digest mismatch".into());
        }
        Ok(())
    }
}

/// Exact analytic memory reconstructed from committed public trades at a
/// specific Core WAL cut. It contains observed events only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketMemoryInitialization {
    pub evidence_sha256: String,
    pub through: Watermark,
    pub formed_ns: u64,
    pub last_recovery_ns: Option<u64>,
    pub memory_h: Vec<Vec<f64>>,
    pub trades: u64,
    pub last_trade_receive_ns: Option<u64>,
}
impl MarketMemoryInitialization {
    fn validate(
        &self,
        parameters: &Parameters,
        parameters_sha256: &str,
        time_origin_ns: u64,
    ) -> Result<()> {
        self.through.validate()?;
        if !is_sha256(&self.evidence_sha256)
            || self.formed_ns < time_origin_ns
            || self.last_recovery_ns.is_some_and(|at| at < time_origin_ns || at > self.formed_ns)
            || (self.trades == 0) != self.last_trade_receive_ns.is_none()
        {
            return Err("invalid market memory initialization identity or cut".into());
        }
        Memory::validate_coordinates(parameters, &self.memory_h)?;
        if self.last_trade_receive_ns.is_some_and(|at| at > self.formed_ns) {
            return Err("market memory initialization trade follows its formation cut".into());
        }
        let expected = crate::joint::controller::fingerprint(&(
            "market-memory-core-wal-replay-v2",
            &self.through,
            time_origin_ns,
            parameters_sha256,
            self.formed_ns,
            self.last_recovery_ns,
            &self.memory_h,
            self.trades,
            self.last_trade_receive_ns,
        ))?;
        if expected != self.evidence_sha256 {
            return Err("market memory initialization digest mismatch".into());
        }
        Ok(())
    }
}

/// The public market law: the traded instrument’s aggressor stream as a marked
/// queue-reactive Hawkes process (final design §3). Channel order follows
/// `parameters.channels`; the Trader looks a side up by its kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketLaw {
    pub time_origin_ns: u64,
    pub instrument: String,
    pub parameters: Parameters,
    pub parameters_sha256: String,
    pub features: Vec<MarketFeature>,
    pub trained_through: Watermark,
    pub qualification: Option<MarketQualification>,
    pub memory_initialization: Option<MarketMemoryInitialization>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_initialization_bound: Option<MemoryInitializationBound>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplacementMarket {
    basis_sha256: String,
    trained_law_sha256: String,
    trained_through: Watermark,
}

impl ReplacementMarket {
    pub(crate) fn new(market: &MarketLaw) -> Result<Self> {
        Ok(Self {
            basis_sha256: market.basis_sha256()?,
            trained_law_sha256: market.trained_law_sha256()?,
            trained_through: market.trained_through.clone(),
        })
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.trained_through.validate()?;
        if !is_sha256(&self.basis_sha256) || !is_sha256(&self.trained_law_sha256) {
            return Err("invalid replacement market identity".into());
        }
        Ok(())
    }

    pub fn covers(&self, market: &MarketLaw) -> Result<bool> {
        if !market.trained_through.covers(&self.trained_through)
            || market.basis_sha256()? != self.basis_sha256
        {
            return Ok(false);
        }
        Ok(market.trained_through.sequence > self.trained_through.sequence
            || market.trained_law_sha256()? == self.trained_law_sha256)
    }
}

impl MarketLaw {
    /// Identity of a trained law across memory initialization and execution updates.
    fn trained_law_sha256(&self) -> Result<String> {
        crate::joint::controller::fingerprint(&(
            "trained-market-law-v1",
            self.basis_sha256()?,
            &self.parameters_sha256,
            &self.trained_through,
            &self.qualification,
        ))
    }

    pub fn basis_sha256(&self) -> Result<String> {
        let channels: Vec<_> = self.parameters.channels.iter()
            .map(|channel| {
                let bins: Vec<_> = channel.marks.bins.iter()
                    .map(|bin| (bin.lower, bin.upper, bin.offset))
                    .collect();
                (channel.kind, channel.mark_scale, bins, channel.marks.tail_start, channel.marks.tail_offset)
            })
            .collect();
        crate::joint::controller::fingerprint(&(
            "market-observation-basis-v2",
            &self.instrument,
            self.time_origin_ns,
            &self.features,
            &self.parameters.beta,
            channels,
        ))
    }

    pub fn shares_memory_basis(&self, previous: &Self) -> bool {
        self.instrument == previous.instrument
            && self.time_origin_ns == previous.time_origin_ns
            && self.features == previous.features
            && self.parameters.beta == previous.parameters.beta
            && self.parameters.channels.len() == previous.parameters.channels.len()
            && self.parameters.channels.iter().zip(&previous.parameters.channels)
                .all(|(new, old)| new.kind == old.kind && new.mark_scale == old.mark_scale)
    }

    pub fn validate(&self) -> Result<()> {
        if self.instrument.trim().is_empty()
            || !is_sha256(&self.parameters_sha256)
            || self.features.first() != Some(&MarketFeature::Intercept)
            || self.features[1..].iter().any(|f| matches!(f, MarketFeature::Intercept))
            || self.features.iter().any(|f| matches!(f, MarketFeature::DepthImbalance { levels: 0 }))
        {
            return Err("invalid market law identity or covariates".into());
        }
        self.parameters.validate(0.0, 10_000)?;
        if let Some(initialization) = &self.memory_initialization {
            initialization.validate(
                &self.parameters,
                &self.parameters_sha256,
                self.time_origin_ns,
            )?;
        }
        if let Some(bound) = &self.memory_initialization_bound {
            bound.validate()?;
            if bound.upper_by_decay.len() != self.parameters.beta.len() {
                return Err("initial memory bound does not match the market law".into());
            }
        }
        if self.parameters.channels[0].weights.len() != self.features.len() {
            return Err("market law weights do not match its covariates".into());
        }
        if self.channel_for_aggressor(1).is_err() || self.channel_for_aggressor(-1).is_err() {
            return Err("market law lacks an aggressor channel".into());
        }
        for (index, feature) in self.features.iter().enumerate() {
            if *feature == MarketFeature::DisabledReference
                && self.parameters.channels.iter().any(|channel| channel.weights.get(index) != Some(&0.0)) {
                return Err("disabled reference has a nonzero weight".into());
            }
        }
        self.trained_through.validate()?;
        if let Some(q) = &self.qualification {
            q.scored_through.validate()?;
            if q.scored_through != self.trained_through
                || !q.exposure_seconds.is_finite()
                || q.exposure_seconds <= 0.0
                || !q.log_likelihood.is_finite()
                || q.events == 0
            {
                return Err("invalid market qualification".into());
            }
        }
        Ok(())
    }
    /// The channel of an aggregate trade whose aggressor is `side` (+1 a
    /// buyer lifting the ask, −1 a seller hitting the bid).
    pub fn channel_for_aggressor(&self, side: i8) -> Result<usize> {
        let kind = match side {
            1 => EventKind::ConsumeAsk,
            -1 => EventKind::ConsumeBid,
            _ => return Err("invalid aggressor side".into()),
        };
        self.parameters
            .channels
            .iter()
            .position(|channel| channel.kind == kind)
            .ok_or_else(|| "market law lacks the aggressor channel".into())
    }
    /// The aggressor side of channel `channel`.
    pub fn aggressor_of_channel(&self, channel: usize) -> Result<i8> {
        match self.parameters.channels.get(channel).map(|c| c.kind) {
            Some(EventKind::ConsumeAsk) => Ok(1),
            Some(EventKind::ConsumeBid) => Ok(-1),
            _ => Err("market law channel is not an aggressor channel".into()),
        }
    }
    pub fn model_time(&self, at_ns: u64) -> Result<f64> {
        model_time(self.time_origin_ns, at_ns)
    }

    /// Upper residual in each decay coordinate at this cut. The memory was
    /// formed from rest, so omitted history contributes only nonnegative mass.
    pub fn memory_error_at(&self, formed_ns: Option<u64>, now_ns: u64) -> Result<Vec<f64>> {
        let p = &self.parameters;
        let formed_ns = formed_ns.ok_or("market memory formation cut is unknown")?;
        let proof = self.memory_initialization_bound.as_ref()
            .filter(|proof| (proof.formed_from_ns..=proof.formed_through_ns).contains(&formed_ns))
            .ok_or("market memory has no absolute initialization bound at its formation cut")?;
        if now_ns < formed_ns {
            return Err("decision precedes market memory formation".into());
        }
        self.model_time(now_ns)?;
        self.model_time(formed_ns)?;
        let age_ns = now_ns.checked_sub(formed_ns)
            .ok_or("decision precedes market memory formation")?;
        let age = if age_ns == 0 {
            Interval::point(0.0)
        } else {
            // Enclose division rounding so the residual bound stays conservative.
            let seconds = age_ns as f64 / 1e9;
            Interval::new(seconds.next_down().max(0.0), seconds.next_up())?
        };
        proof.upper_by_decay.iter().zip(&p.beta).map(|(&bound, &beta)| {
            if bound == 0.0 || now_ns == formed_ns {
                return Ok(bound);
            }
            let decay = age.scale(-beta)?.exp()?.probability()?;
            Ok(decay.scale(bound)?.upper.min(bound))
        }).collect()
    }
}

/// Seconds since the model's fixed time origin, exact to f64 over 2^53 ns.
pub fn model_time(time_origin_ns: u64, at_ns: u64) -> Result<f64> {
    let offset = at_ns
        .checked_sub(time_origin_ns)
        .ok_or("model timestamp precedes fixed time origin")?;
    if offset > (1u64 << 53) {
        return Err("model timestamp exceeds fixed-origin precision domain".into());
    }
    Ok(offset as f64 / 1e9)
}

#[cfg(test)]
mod answer_mass_tests {
    use super::AnswerMass;

    /// (mass-normalized) mean and variance of a discrete law, as a mass on
    /// [0, its last time].
    fn mass_of(law: &[(f64, f64)]) -> AnswerMass {
        let total: f64 = law.iter().map(|atom| atom.1).sum();
        let mean = law.iter().map(|atom| atom.0 * atom.1).sum::<f64>() / total;
        let variance = law.iter().map(|atom| (atom.0 - mean).powi(2) * atom.1).sum::<f64>() / total;
        AnswerMass { seconds: law.iter().map(|atom| atom.0).fold(0.0, f64::max), mean_seconds: mean, variance, mass: total }
    }

    fn laws() -> Vec<Vec<(f64, f64)>> {
        vec![
            vec![(0.010, 0.5), (0.030, 0.5)],
            vec![(0.004, 0.7), (0.011, 0.2), (0.090, 0.1)],
            (1..=40).map(|i| (0.003 + 0.002 * f64::from(i), 1.0 / f64::from(i))).collect(),
            vec![(0.020, 1.0)],
        ]
    }

    /// E[(T − k)⁺] − (c − k)⁺ of every law is within the hinge gap of its
    /// mean and variance, at every kink; and the two-point law at c ± s
    /// with the kink at c reaches it.
    #[test]
    fn hinge_gap_bounds_every_law_of_its_moments() {
        for law in laws() {
            let mass = mass_of(&law);
            for step in 0..=120 {
                let kink = 0.001 * f64::from(step);
                let expected = law.iter().map(|atom| (atom.0 - kink).max(0.0) * atom.1).sum::<f64>() / mass.mass;
                let gap = expected - (mass.mean_seconds - kink).max(0.0);
                assert!(gap >= -1e-15 && gap <= mass.hinge_gap(kink) + 1e-15, "kink {kink}: {gap} past {}", mass.hinge_gap(kink));
            }
        }
        let even = mass_of(&[(0.010, 0.5), (0.030, 0.5)]);
        assert!((even.hinge_gap(0.020) - 0.005).abs() < 1e-15);
        // Linear over the support: a kink at or past the last time.
        assert_eq!(even.hinge_gap(0.030), 0.0);
        assert_eq!(even.hinge_gap(0.0), 0.0);
    }

    /// A function linear between kinks, read at the mean: within the sum of
    /// its slope changes times the hinge gaps. One with a second derivative
    /// between kinks (t·K(t) for a piecewise linear K): within the pieces'
    /// curvature gaps, or ½·sup|g″|·s², plus its slope changes'.
    #[test]
    fn reads_at_the_mean_are_within_the_gaps() {
        let knots = [0.0, 0.008, 0.020, 0.050];
        let values = [0.0, 0.30, 0.42, 0.45];
        let slope = |j: usize| if j + 1 < knots.len() { (values[j + 1] - values[j]) / (knots[j + 1] - knots[j]) } else { 0.0 };
        let k = |t: f64| {
            let j = knots.iter().rposition(|&knot| knot <= t).unwrap_or(0);
            values[j] + slope(j) * (t - knots[j])
        };
        for law in laws() {
            let mass = mass_of(&law);
            let over = |g: &dyn Fn(f64) -> f64| law.iter().map(|atom| g(atom.0) * atom.1).sum::<f64>() / mass.mass;
            let kinks: f64 = (1..knots.len()).map(|j| (slope(j) - slope(j - 1)).abs() * mass.hinge_gap(knots[j])).sum();
            let off = (over(&k) - k(mass.mean_seconds)).abs();
            assert!(off <= kinks + 1e-15, "{off} past {kinks}");
            let timed = |t: f64| t * k(t);
            let curved: f64 = (0..knots.len() - 1).map(|j| 2.0 * slope(j).abs() * mass.curvature_gap(knots[j], knots[j + 1])).sum();
            let steepest = (0..knots.len() - 1).map(|j| 2.0 * slope(j).abs()).fold(0.0, f64::max);
            let jumps: f64 = (1..knots.len()).map(|j| knots[j] * (slope(j) - slope(j - 1)).abs() * mass.hinge_gap(knots[j])).sum();
            let off = (over(&timed) - timed(mass.mean_seconds)).abs();
            assert!(off <= curved.min(0.5 * steepest * mass.variance) + jumps + 1e-15, "{off}");
        }
        // The curvature gap of the whole support is at least the true
        // ½·s² of a quadratic there, and never negative.
        let mass = mass_of(&laws()[2]);
        assert!(mass.curvature_gap(0.0, mass.seconds) >= 0.5 * mass.variance - 1e-15);
        assert_eq!(mass.curvature_gap(0.2, 0.3), 0.0);
    }
}

#[cfg(test)]
mod memory_tests {
    use super::*;
    use crate::joint::hawkes::{Channel, MarkBin, MarkLaw};

    #[test]
    fn memory_residual_bound_is_formation_cut_scoped() -> Result<()> {
        let origin = 1_000_000_000;
        let formed = origin + 1_000_000_000;
        let parameters_sha256 = "1".repeat(64);
        let mut law = MarketLaw {
            time_origin_ns: origin,
            instrument: "BTCUSDC".into(),
            parameters: Parameters {
                beta: vec![0.5, 2.0],
                excitation: vec![vec![vec![0.1, 0.1]; 2]; 2],
                channels: [EventKind::ConsumeBid, EventKind::ConsumeAsk]
                    .map(|kind| Channel {
                        kind,
                        cap: 1.0,
                        weights: vec![0.0],
                        mark_scale: 1.0,
                        marks: MarkLaw {
                            bins: vec![MarkBin { lower: 1, upper: 1, offset: 0, probability: 1.0 }],
                            tail_start: 2,
                            tail_probability: 0.0,
                            tail_success: 0.5,
                            tail_offset: 0,
                        },
                    })
                    .to_vec(),
            },
            parameters_sha256: parameters_sha256.clone(),
            features: vec![MarketFeature::Intercept],
            trained_through: Watermark { sequence: 1, chain_sha256: "2".repeat(64) },
            qualification: None,
            memory_initialization: None,
            memory_initialization_bound: None,
        };
        law.validate()?;
        let late = formed + 60_000_000_000;
        assert!(law.memory_error_at(Some(formed), late).is_err());

        let mut proof = MemoryInitializationBound {
            evidence_sha256: "4".repeat(64),
            assumption_parameters_sha256: parameters_sha256.clone(),
            through: Watermark { sequence: 1, chain_sha256: "2".repeat(64) },
            formed_from_ns: formed,
            formed_through_ns: formed,
            upper_by_decay: vec![2.0, 4.0],
            confidence: 0.999,
            method: MemoryResidualMethod::StationarySubcriticalHawkesMarkov,
        };
        proof.evidence_sha256 = crate::joint::controller::fingerprint(&(
            "memory-residual-bound-v3",
            proof.method,
            &proof.assumption_parameters_sha256,
            &proof.through,
            proof.formed_from_ns,
            proof.formed_through_ns,
            proof.confidence,
            &proof.upper_by_decay,
        ))?;
        law.memory_initialization_bound = Some(proof);
        law.validate()?;
        assert!(law.memory_error_at(Some(formed + 1), late).is_err());
        assert_eq!(law.memory_error_at(Some(formed), formed)?, vec![2.0, 4.0]);

        Ok(())
    }
}

/// Own-order lifecycle evidence the execution law rests on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionEvidence {
    /// Durable own Maker attempts observed to a terminal state.
    pub attempts: u64,
    pub fills: u64,
    pub partial_fills: u64,
    pub cancels: u64,
    pub rejections: u64,
    /// Resting exposure of own Maker orders, seconds.
    pub exposure_seconds: f64,
    /// Best-quote changes of the canonical book not explained by an
    /// aggregate trade, per side, and the covered seconds they were counted on.
    pub touch_shifts: [u64; 2],
    pub touch_shift_up: [u64; 2],
    pub touch_exposure_seconds: f64,
    pub tracked_orders: u64,
    pub through: Watermark,
}

/// The law of the external queue ahead of an own resting order leaving
/// without a trade (final design §6, §12): a public base law and its
/// private calibration.
///
/// Base law (public data only): every ordinary lot displayed at a touch
/// level is removed without a trade at the same rate, the identifiable
/// removed lots over the displayed lot-seconds of the best level of that
/// side. "Identifiable" is the fall of the level that no aggregate trade
/// at its price accounts for; a removal offset by an addition inside one
/// depth update is not observable and not counted. It is the continuous
/// form of the design's uniform (hypergeometric) allocation and a testable
/// hypothesis, not a fact.
///
/// Calibration (own orders only): ω, the rate at which an external lot
/// ahead of an own order leaves relative to one behind it. This one ω is
/// the odds of the removal allocation of the queue belief (Fisher's
/// noncentral hypergeometric law, `QueueBelief::remove`), the rate ratio of
/// the forward law (`ahead_rate`) and the parameter the labels estimate
/// (`AheadRemovals`), from the removals ahead of own resting generations
/// that their fills and the prints identify. ω = 1 without own evidence:
/// the base law itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueRemovalLaw {
    /// Removals per displayed lot and second at the best bid (0) and the
    /// best ask (1), 1/s.
    pub per_lot_second: [f64; 2],
    /// ω: the removal rate of a lot ahead of an own order over that of a lot
    /// behind it.
    pub ahead_odds: f64,
    pub evidence: QueueRemovalEvidence,
}

fn entry_cohorts_empty(cohorts: &[EntryCohort]) -> bool {
    cohorts.is_empty()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueRemovalEvidence {
    /// Exact-context prospective cohort, accumulated on actual accepted
    /// generations. Its mixture is the L2 structural prediction; censored
    /// generations and hidden intra-frame turnover keep separate support.
    #[serde(default, skip_serializing_if = "entry_cohorts_empty")]
    pub entry_cohorts: std::sync::Arc<[EntryCohort]>,
    /// Identifiable removed lots at the best bid and ask, and the displayed
    /// lot-seconds they were counted on.
    pub removed_lots: [f64; 2],
    pub lot_seconds: [f64; 2],
    /// Own resting generations whose label matured: those a fill reached
    /// and those that ended unreached (left-censored).
    pub reached_generations: u64,
    pub unreached_generations: u64,
    /// Generations with removal information (a positive expected count and
    /// slope), and the weighted least-squares sums of θ = ln ω over them,
    /// undiscounted: Σ h_obs and Σ J, which are Σ s·y/μ and Σ s²/μ where K is
    /// exact (`QueueRemovalCalibration` in the Learner).
    pub informative_generations: u64,
    pub odds_score: f64,
    pub odds_information: f64,
    /// The private information behind `ahead_odds` (final design §12,
    /// I′ = I₀ + ρ(I − I₀) + J): the prior exposure, the discounted exposure
    /// and removals of the matured labels, and the forgetting rate η (1/s)
    /// their own forward error gave.
    pub information: CalibrationInformation,
}

/// Structural entry CDF and censoring at a local decision context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EntryCohort {
    pub side: i8,
    pub depth: i64,
    pub offset_from_touch: i64,
    pub amend: bool,
    pub observed: u64,
    pub accepted: u64,
    /// Sum of conditional L2 bridge probabilities by ahead lots. Each path
    /// is paired with its own exchange effect evidence before accumulation.
    /// Unobserved accepted paths have no structural estimate.
    pub bridge_mass: std::collections::BTreeMap<i64, f64>,
    #[serde(default)]
    pub reached: u64,
    #[serde(default)]
    pub censored: u64,
}

/// One private calibration's information state as published with the law
/// (final design §12): θ̂ = (h₀ + h)/(I₀ + I), the data part discounted by
/// ρ = exp(−η Δt) between labels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationInformation {
    pub prior_information: f64,
    pub prior_vector: f64,
    pub information: f64,
    pub vector: f64,
    /// η, 1/s: zero keeps every matured label.
    pub forgetting_per_second: f64,
    /// Matured labels consumed (each once).
    pub labels: u64,
}

impl CalibrationInformation {
    pub fn validate(&self) -> Result<()> {
        if [self.prior_information, self.information, self.forgetting_per_second].iter()
            .any(|value| !(value.is_finite() && *value >= 0.0))
            || !(self.prior_vector.is_finite() && self.vector.is_finite())
        {
            return Err("invalid calibration information".into());
        }
        Ok(())
    }
}

/// The necessary fill-conditional price residual (final design §6, §12):
/// what the reference price does by the decision's common endpoint beyond
/// the public conditional response, given that an own order was filled.
/// Base law: zero residual (the public conditional response itself).
/// Private calibration: the mean residual per filled lot of own bids (0)
/// and own asks (1), in price ticks, from own fills whose endpoints
/// matured, overlapping labels counted as one dependent block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillPriceResidualLaw {
    pub ticks: [f64; 2],
    pub information: [CalibrationInformation; 2],
}

impl FillPriceResidualLaw {
    /// The residual of a fill of an order on `side` (+1 a bid, −1 an ask).
    pub fn of_side(&self, side: i8) -> f64 {
        self.ticks[usize::from(side < 0)]
    }

    pub fn validate(&self) -> Result<()> {
        if self.ticks.iter().any(|value| !value.is_finite()) {
            return Err("invalid fill price residual".into());
        }
        self.information.iter().try_for_each(CalibrationInformation::validate)
    }
}

/// Historical execution-fee residual from the venue's booked commissions,
/// relative to the official fee schedule frozen with each forecast. The
/// observed mean is an empirical calibration interval, not a confidence
/// bound for future fees.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeeResidualLaw {
    /// Mean booked-fee deviation per unit of notional money.
    pub observed_mean_rate: Interval,
    pub observations: u64,
    /// Official schedule and contract unit mapping under which the mean was
    /// observed. None on older checkpoints whose aggregate crossed schedules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<super::reward::MakerFeeScheduleIdentity>,
}

impl FeeResidualLaw {
    pub const ZERO: Self = Self {
        observed_mean_rate: Interval { lower: 0.0, upper: 0.0 },
        observations: 0,
        schedule: None,
    };

    fn no_observations() -> Self {
        Self::ZERO
    }

    fn is_zero(&self) -> bool {
        *self == Self::ZERO
    }

    pub fn validate(&self) -> Result<()> {
        self.observed_mean_rate.validate()?;
        if self.observations == 0 && self.observed_mean_rate != Interval::point(0.0) {
            return Err("fee residual exists without booked-fee observations".into());
        }
        Ok(())
    }
}

impl QueueRemovalLaw {
    /// The rate at which one lot ahead of an own order on `side` (+1 a
    /// bid, −1 an ask) leaves without a trade, 1/s, with `ahead` external
    /// lots ahead among `level` others displayed at its price. The base
    /// rate κ is per displayed lot, so the level loses κL per second; a lot
    /// ahead leaves at ω times the rate r of one behind, κL = r(ωa + L − a),
    /// and so at ωκL/(ωa + L − a): the lots ahead never leave faster than
    /// the whole level. κ at ω = 1, or with nothing behind (L = a).
    pub fn ahead_rate(&self, side: i8, ahead: i64, level: i64) -> f64 {
        let ahead = ahead.max(0) as f64;
        let level = (level.max(0) as f64).max(ahead);
        let rate = self.per_lot_second[usize::from(side < 0)];
        if level <= 0.0 {
            return rate * self.ahead_odds;
        }
        rate * self.ahead_odds * level / (self.ahead_odds * ahead + level - ahead)
    }

    pub fn validate(&self) -> Result<()> {
        let evidence = &self.evidence;
        let mut previous = None;
        for cohort in evidence.entry_cohorts.iter() {
            let key = (cohort.side, cohort.depth, cohort.offset_from_touch, cohort.amend);
            if previous.is_some_and(|last| last >= key) || !matches!(cohort.side, -1 | 1)
                || cohort.depth < 0 || cohort.accepted == 0 || cohort.observed > cohort.accepted
                || cohort.reached.saturating_add(cohort.censored) > cohort.accepted
                || cohort.bridge_mass.iter().any(|(a, p)| *a < 0 || !p.is_finite() || *p < 0.0)
                || (cohort.bridge_mass.values().sum::<f64>() - cohort.observed as f64).abs()
                    > 1e-9 * (cohort.observed as f64).max(1.0) {
                return Err("invalid FIFO entry cohort".into());
            }
            previous = Some(key);
        }
        if self.per_lot_second.iter().any(|rate| !(rate.is_finite() && *rate >= 0.0))
            || !(self.ahead_odds.is_finite() && self.ahead_odds > 0.0)
            || evidence.removed_lots.iter().chain(&evidence.lot_seconds)
                .chain([&evidence.odds_information])
                .any(|value| !(value.is_finite() && *value >= 0.0))
            || !evidence.odds_score.is_finite()
            || evidence.lot_seconds.iter().any(|exposure| *exposure <= 0.0)
        {
            return Err("invalid queue removal law".into());
        }
        evidence.information.validate()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOperation {
    Post,
    Cancel,
    Amend,
}

/// The own-execution law (final design §5): what the public aggressor
/// stream does to an own passive order, as far as real own-order
/// lifecycles identify it. Every unidentified quantity keeps its full
/// support as an interval; nothing here is a default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionLaw {
    /// How the queue ahead of an own order leaves without a trade. None
    /// (Unknown) until the public depth has covered exposure.
    #[serde(deserialize_with = "Option::deserialize")]
    pub queue_removal: Option<QueueRemovalLaw>,
    /// Private residual of the fill-conditional price change; zero without
    /// matured labels: the public conditional response alone (the base law).
    pub fill_price_residual: FillPriceResidualLaw,
    /// Matured private fee feedback, applied around the current official
    /// schedule by quote valuation.
    #[serde(default = "FeeResidualLaw::no_observations", skip_serializing_if = "FeeResidualLaw::is_zero")]
    pub fee_residual: FeeResidualLaw,
    /// The command law (final design §6): for Post, Cancel and Amend, the
    /// time from a decision cut to the venue's answer that proves the
    /// effect, and the share of each answer. None only before the Learner
    /// formed any law; an operation with no base law has no points.
    #[serde(deserialize_with = "Option::deserialize")]
    pub confirmation_latency: Option<ConfirmationLatencyLaw>,
    pub evidence: ExecutionEvidence,
}

/// One retained point of a command's answer-time law: the law at
/// `seconds`, and the first two moments of the mass the point adds over
/// the point before it (`ConfirmationLatencyLaw`, the two kinds of read).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmationLatencyPoint {
    /// Seconds from the decision cut.
    pub seconds: f64,
    /// The cumulative incidence at `seconds`: the probability that a
    /// command of the operation has been answered with this outcome within
    /// it (#407 K2 point command law).
    pub point: f64,
    /// c: the mean answer time, seconds from the cut, of the mass this
    /// point adds (`point` less the point before it), computed by the
    /// Learner from every atom of the full samples' law in it. Every such
    /// atom lies in [0, `seconds`], so 0 ≤ c ≤ `seconds`. `seconds` itself
    /// for a point that adds no mass.
    pub mean_seconds: f64,
    /// s²: the variance, seconds², of the answer time within that mass, at
    /// most c·(`seconds` − c) (a law on [0, `seconds`] of mean c). A law
    /// convolved from published laws (the resend law) carries the sums of
    /// its factors' means and variances, exactly (independent sums), and
    /// the merged groups' by the law of total variance.
    pub variance: f64,
}

impl ConfirmationLatencyPoint {
    /// A point whose added mass is one atom at its own time.
    pub fn at(seconds: f64, point: f64) -> Self {
        Self { seconds, point, mean_seconds: seconds, variance: 0.0 }
    }
}

/// The mass one retained point of an answer law adds, as an expectation
/// read takes it (`ConfirmationLatencyLaw::masses`): `mass` of answers by
/// `seconds`, of mean time `mean_seconds` and variance `variance`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnswerMass {
    pub seconds: f64,
    pub mean_seconds: f64,
    pub variance: f64,
    pub mass: f64,
}

impl AnswerMass {
    /// The most E[(T − k)⁺] exceeds (c − k)⁺ for an answer time T of this
    /// mass's mean c and variance s² on [0, `seconds`]: zero for a kink at
    /// or past `seconds` or at or before zero (the function is linear on
    /// the support), otherwise ½(√(s² + (c − k)²) − |c − k|), the largest
    /// Jensen gap of a hinge over every law of that mean and variance. An
    /// expectation of a function with a slope change Δ at k read at c is off
    /// by at most |Δ| times it, per unit of mass.
    pub fn hinge_gap(&self, kink: f64) -> f64 {
        if !(kink > 0.0 && kink < self.seconds) || !(self.variance > 0.0) {
            return 0.0;
        }
        let apart = (self.mean_seconds - kink).abs();
        // √(s² + a²) − a = s²/(√(s² + a²) + a), without cancellation.
        0.5 * self.variance / ((self.variance + apart * apart).sqrt() + apart)
    }

    /// ∫_a^b of `hinge_gap`'s bound over the kinks k in [a, b] ∩ (0,
    /// `seconds`): what a function of second derivative within ±1 on [a, b]
    /// adds to the gap of its expectation read at c, per unit of mass, kink
    /// by kink at each one's own worst law. One law's gaps integrate to s²/2
    /// over all kinks, so a reader takes the smaller of this sum over its
    /// pieces and ½·sup|g″|·s².
    pub fn curvature_gap(&self, from: f64, to: f64) -> f64 {
        let (from, to) = (from.max(0.0), to.min(self.seconds));
        if !(to > from) || !(self.variance > 0.0) {
            return 0.0;
        }
        // ∫ ½(√(s² + x²) − |x|) dx, x = k − c: the antiderivative
        // ¼(x√(s² + x²) + s² asinh(x/s) − x|x|), odd in x.
        let deviation = self.variance.sqrt();
        let primitive = |x: f64| {
            let root = (self.variance + x * x).sqrt();
            // x(√(s² + x²) − |x|) = x s²/(√(s² + x²) + |x|).
            0.25 * (x * self.variance / (root + x.abs()) + self.variance * (x / deviation).asinh())
        };
        (primitive(to - self.mean_seconds) - primitive(from - self.mean_seconds)).max(0.0)
    }
}

/// Where the answer law of one command operation comes from (final design
/// §6, cold start).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandLawSource {
    /// No observed response clock of the order-entry channel: the base law
    /// is missing and the operation has no points.
    #[default]
    Missing,
    /// No matured command of the operation yet. The law is the observed
    /// response clock of other real requests on the same order-entry
    /// channel: a labelled structural hypothesis, not an observation of
    /// this operation. It gives the answer clock only; the outcome shares
    /// keep the support the venue's rules give them.
    ChannelResponseClock,
    /// That base law calibrated by proportional hazards on the operation's
    /// own matured commands.
    CalibratedChannelResponseClock,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandLawBasis {
    pub source: CommandLawSource,
    /// Observed round trips of other real requests behind the base law.
    pub channel_samples: u64,
    /// Matured decision commands of the operation behind the law.
    pub own_samples: u64,
    /// The hazard ratio of the operation's answer clock, from durable
    /// socket Send, against the base law; 1 without own commands.
    pub hazard_ratio: f64,
    /// Sent decision commands whose local delay from the cut to the durable
    /// Send was measured and shifts the law from the decision cut. Zero:
    /// no send delay has been measured, and the law starts at Send.
    pub local_samples: u64,
    /// Whether the outcome shares are known (the operation has an answer
    /// of its own). False: only the answer clock (`answered`) is published
    /// and the outcome keeps the support the venue's rules give it.
    pub outcome_share_known: bool,
    /// The share of answers that were rejections (discounted rejections
    /// over discounted answers, final design §12), and for an amendment the
    /// share that terminated the order. None before the first answer.
    #[serde(deserialize_with = "Option::deserialize")]
    pub rejection_share: Option<f64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub termination_share: Option<f64>,
    /// Where `rejection_share` comes from.
    pub rejection_source: ShareSource,
}

/// The source of a command's rejection share (final design §6, §12).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareSource {
    /// No answer yet and no structural statement: Unknown.
    #[default]
    Unknown,
    /// Estimated from the operation's own answers.
    OwnAnswers,
    /// A Cancel of a healthy channel with its request admitted, before its
    /// first answer: the structural hypothesis that the venue refuses it
    /// with share zero, from the construction of this system (a refusal
    /// that leaves the order in the book is only a rate limit, excluded by
    /// the request budget's admission, or a defect of the request itself,
    /// which stops the service; every other error leaves the command
    /// unknown and blocks every decision until a query settles it) and the
    /// venue's published error codes. It ends with the first refused Cancel
    /// observed.
    StructuralNoCancelRefusal,
}

/// The time from a decision cut to a command's settlement, for Post,
/// Cancel and Amend, by outcome (final design §6, §12): applied
/// (`operations`), terminated instead of amended (`amend_terminated`) and
/// rejected (`rejected`), each a cumulative incidence F_c(t) = p_c·R(t), R the
/// resolution clock (`answered`) and p_c the outcome's share.
///
/// A command is settled by the venue's answer within the request timeout
/// or, past it, by a query of the order by its identity (§11, §16.3), so R
/// tends to one. Its base law is the observed response clock of real
/// requests on the same order-entry channel on [0, timeout], calibrated by
/// proportional hazards on the operation's own matured commands, with the
/// query rounds after it. The operation's own settled commands replace it
/// step by step. The answer clock is anchored at the decision cut by the
/// measured delay to durable socket Send. Exchange-clock evidence can
/// separately bound a venue effect interval for exposure competition.
/// The answer clock measures when that effect has been proven.
///
/// The Learner publishes each law thinned to the resolution of its m + n
/// samples (about √(m + n) points), and with each retained point the mean
/// and the variance of the answer time within the mass the point adds
/// (`ConfirmationLatencyPoint::mean_seconds`, `variance`), computed from
/// every atom of the full samples' law. A published law is read in one of
/// two ways, each with its own numerical error:
/// - A value of the law at a time (the share answered by a time, a
///   command's conditional clock at its age, a tail): the step law
///   (`seconds`, `point`), within `thinning` of the full samples' law.
/// - An expectation E[g(T)] of a function of the answer time T (a flight's
///   fills, marks and seconds over its answers): each point's mass
///   (`masses`) read at its mean c. The means are the full law's, so a
///   linear g is read exactly; a g with a second derivative within ±G is
///   off by at most ½·G·s² per unit of mass, and a slope change Δ at a time
///   k inside a mass's support by at most |Δ|·½(√(s² + (c − k)²) − |c − k|)
///   (`AnswerMass::curvature_gap`, `hinge_gap`). The reader, who knows g,
///   forms the bound; `thinning` takes no part in it.
///
/// Per law, sup |published − the law of the full samples| of the first
/// read is published in its two parts, which are of different kinds (final
/// design §4, §11):
/// - `thinning`: what the thinning skipped, a numerical error of the
///   published step law: the largest rise skipped between two retained
///   points. For a law thinned once (the resolution clock R, its direct
///   part and every law scaled from them) it is zero at the law's own
///   retained points: there the published value is the thinned law's.
///   The resend law is convolved from thinned laws, so its thinning (every
///   round's, at its weight) holds at every time.
/// - `resolution`: the sample sketches' gaps (the local delays, the
///   channel's round trips and the own answers, each at its weight) and
///   the query or resend rounds not unrolled. It is the resolution of the
///   evidence behind the law, a statistical prediction error of the
///   identified model: it belongs to calibration and to how far a ranking
///   can be trusted, not to the numerical error, and it stays at a retained
///   point.
/// `discretization()` is their sum: the whole distance of the published
/// law from the full samples' law, for a reader that needs one number
/// (the conditional clock of a command in flight).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmationLatencyLaw {
    /// Post, Cancel and Amend, each sorted by strictly increasing time;
    /// empty without a base law or before the operation's first answer
    /// (`CommandLawBasis::outcome_share_known`).
    pub operations: [Vec<ConfirmationLatencyPoint>; 3],
    /// The bare resolution clock R of Post, Cancel and Amend, whatever the
    /// outcome: the probability that the command is settled within s of the
    /// cut, by a direct answer within the request timeout or, past it, by a
    /// query of the order by its identity (final design §6, §11). It tends
    /// to one: no command stays unanswered for ever. Empty without a base
    /// law. Each outcome's incidence is its share times R.
    pub answered: [Vec<ConfirmationLatencyPoint>; 3],
    /// The direct-answer part of `answered`: settled by the venue's answer
    /// within the request timeout. `answered` less this is the query branch.
    pub direct_answered: [Vec<ConfirmationLatencyPoint>; 3],
    /// The two parts of sup |published − full-sample law| of
    /// `direct_answered`.
    pub direct_thinning: [f64; 3],
    pub direct_resolution: [f64; 3],
    /// The time law, from the first Cancel's cut, of a resting order
    /// leaving the book under the policy that sends a Cancel again whenever
    /// the venue refuses it (the reference cycle's policy): applied by a
    /// direct answer or found gone by the query, after any number of
    /// resends. It tends to one; `thinning[1]` and `resolution[1]` bound
    /// its published error (the unrolled remainder in the latter). None
    /// before the first
    /// answered Cancel (the shares are Unknown).
    #[serde(deserialize_with = "Option::deserialize")]
    pub cancel_gone: Option<Vec<ConfirmationLatencyPoint>>,
    /// The order-entry client's request timeout, seconds: the direct
    /// answers end there and the query branch starts.
    #[serde(deserialize_with = "Option::deserialize")]
    pub request_timeout_seconds: Option<f64>,
    pub basis: [CommandLawBasis; 3],
    /// Amendments the venue terminated instead of amending, built like
    /// `operations`. None (Unknown) before the first answered amendment:
    /// the venue's rules give that outcome a support, not a probability.
    #[serde(deserialize_with = "Option::deserialize")]
    pub amend_terminated: Option<Vec<ConfirmationLatencyPoint>>,
    /// Post, Cancel and Amend: the cumulative incidence of a rejection,
    /// built like `operations`. None (Unknown) before the operation's first
    /// answer: the rejection share has no base law. With it, a command sent
    /// `a` seconds before the cut and still unanswered is rejected with
    /// P = (F_rej(∞) − F_rej(a))/(1 − F_app(a) − F_term(a) − F_rej(a)).
    pub rejected: [Option<Vec<ConfirmationLatencyPoint>>; 3],
    /// The two parts of sup |published − full-sample law| of Post, Cancel,
    /// Amend and the terminated amendments (see the type's description).
    pub thinning: [f64; 4],
    pub resolution: [f64; 4],
    /// Post, Cancel and Amend: an upper bound, seconds from the cut, on
    /// E[settlement time | settled after the last published point of
    /// `answered`]. The mass past that point is the query rounds not
    /// unrolled (within `resolution`); each further round adds one
    /// request timeout with the channel's probability of no answer, so the
    /// bound is the local delay's largest atom plus the expected round of
    /// the remainder plus one timeout. None without a base law, or when no
    /// round trip of the channel came within the timeout (no bound).
    pub answered_tail_seconds: [Option<f64>; 3],
}

impl ConfirmationLatencyLaw {
    /// sup |published − full-sample law| of Post, Cancel, Amend and the
    /// terminated amendments: `thinning` + `resolution`, at most one.
    pub fn discretization(&self) -> [f64; 4] {
        std::array::from_fn(|law| (self.thinning[law] + self.resolution[law]).min(1.0))
    }

    fn index(operation: CommandOperation) -> usize {
        match operation {
            CommandOperation::Post => 0,
            CommandOperation::Cancel => 1,
            CommandOperation::Amend => 2,
        }
    }

    /// The point CDF of `points` at `seconds` by binary search: the value
    /// at the latest retained time at or before it, zero before the first.
    /// None when `seconds` is not a time.
    fn point_cdf(points: &[ConfirmationLatencyPoint], seconds: f64) -> Option<f64> {
        if !(seconds.is_finite() && seconds >= 0.0) {
            return None;
        }
        let before = points.partition_point(|point| point.seconds <= seconds);
        Some(before.checked_sub(1).map_or(0.0, |index| points[index].point))
    }

    /// The masses the retained points of a published law add, in time
    /// order, for an expectation read (the type's description): zero-mass
    /// points are left out.
    pub fn masses(points: &[ConfirmationLatencyPoint]) -> Vec<AnswerMass> {
        let mut held = 0.0_f64;
        points.iter().filter_map(|point| {
            let mass = point.point - held;
            held = held.max(point.point);
            (mass > 0.0).then_some(AnswerMass {
                seconds: point.seconds, mean_seconds: point.mean_seconds, variance: point.variance, mass,
            })
        }).collect()
    }

    /// `masses` of the resend law of a Cancel (`cancel_gone`). None before
    /// the first answered Cancel.
    pub fn cancel_gone_masses(&self) -> Option<Vec<AnswerMass>> {
        self.cancel_gone.as_deref().map(Self::masses)
    }

    fn laws(&self) -> impl Iterator<Item = &Vec<ConfirmationLatencyPoint>> {
        self.operations.iter().chain(&self.answered).chain(&self.direct_answered).chain(self.amend_terminated.as_ref())
            .chain(self.cancel_gone.as_ref())
            .chain(self.rejected.iter().flatten())
    }

    /// The times at which the point answer laws of a Cancel and an Amend
    /// step, increasing: an order whose command is in flight stays exposed
    /// to one of them (#407 K6).
    pub fn in_flight_knots(&self) -> Vec<f64> {
        let mut knots: Vec<f64> = self.cancel_gone.iter().flatten().chain(&self.operations[2])
            .chain(self.amend_terminated.iter().flatten()).chain(self.rejected[2].iter().flatten())
            .map(|point| point.seconds).collect();
        knots.sort_unstable_by(f64::total_cmp);
        knots.dedup();
        knots
    }

    /// The last step of `in_flight_knots`: past it no retained answer ends
    /// a command's flight. Zero without retained Cancel or Amend evidence.
    pub fn in_flight_seconds(&self) -> f64 {
        self.in_flight_knots().last().copied().unwrap_or(0.0)
    }

    /// E[F(T)] of the point CDF F behind `points` at a random time T with
    /// P(T ≥ s) = `reached(s)`: F steps by ΔF_i at its retained times s_i, so
    /// E[F(T)] = Σ_i ΔF_i P(T ≥ s_i). `reached` is read at those times only.
    fn point_cdf_over(points: &[ConfirmationLatencyPoint], reached: &dyn Fn(f64) -> f64) -> f64 {
        let (mut total, mut before) = (0.0, 0.0);
        for point in points {
            total += (point.point - before) * reached(point.seconds);
            before = point.point;
        }
        total
    }

    /// The rejection share of a new Post from the matured own Posts, a
    /// point: the Core never gives up a sent command (it stays Unknown until
    /// a query settles it, final design §11, §16.3), so every sent Post is
    /// answered and ρ, the discounted share of rejections among them, is the
    /// share of a new Post. None before the first answered Post.
    pub fn post_rejection_interval(&self) -> Option<Interval> {
        self.basis[0].rejection_share.filter(|share| (0.0..=1.0).contains(share)).map(Interval::point)
    }

    /// `rejected_point` over a random time, as `confirmed_point_over`.
    pub fn rejected_point_over(&self, operation: CommandOperation, reached: &dyn Fn(f64) -> f64) -> Option<f64> {
        self.rejected[Self::index(operation)].as_ref().map(|points| Self::point_cdf_over(points, reached))
    }

    /// What the point law of `operation` rests on.
    pub fn basis(&self, operation: CommandOperation) -> &CommandLawBasis {
        &self.basis[Self::index(operation)]
    }

    /// E[P(applied and answered within T of the cut)] over a random time
    /// T with P(T ≥ s) = `reached(s)` (#407 K2): the command's answer time
    /// integrated against the time of a review node on the law's own steps.
    /// None when the operation has no base law.
    pub fn confirmed_point_over(&self, operation: CommandOperation, reached: &dyn Fn(f64) -> f64) -> Option<f64> {
        let points = &self.operations[Self::index(operation)];
        (!points.is_empty()).then(|| Self::point_cdf_over(points, reached))
    }

    /// `terminated_point` over a random time, as `confirmed_point_over`.
    pub fn terminated_point_over(&self, reached: &dyn Fn(f64) -> f64) -> Option<f64> {
        self.amend_terminated.as_ref().map(|points| Self::point_cdf_over(points, reached))
    }

    /// Every time at which a point CDF of this law steps, increasing: the
    /// nodes of an integral against it.
    pub fn step_seconds(&self) -> Vec<f64> {
        let mut seconds: Vec<f64> = self.laws().flatten().map(|point| point.seconds)
            .filter(|seconds| seconds.is_finite()).collect();
        seconds.sort_by(f64::total_cmp);
        seconds.dedup();
        seconds
    }

    /// Point P(applied and answered within `seconds` of the cut) (#407 K2),
    /// O(log points). None without a base law of the operation.
    pub fn confirmed_point(&self, operation: CommandOperation, seconds: f64) -> Option<f64> {
        let points = &self.operations[Self::index(operation)];
        if points.is_empty() {
            return None;
        }
        Self::point_cdf(points, seconds)
    }

    /// Point P(the venue rejected the command and answered within
    /// `seconds` of the cut) (#409 M4). None before the operation's first
    /// answer; zero everywhere when no answer of it was a rejection.
    pub fn rejected_point(&self, operation: CommandOperation, seconds: f64) -> Option<f64> {
        Self::point_cdf(self.rejected[Self::index(operation)].as_ref()?, seconds)
    }

    /// Point P(the command is settled, whatever its outcome, within
    /// `seconds` of the cut) (`answered`, #409 M4): published from the base
    /// law before the operation's first answer. None without a base law.
    pub fn answered_point(&self, operation: CommandOperation, seconds: f64) -> Option<f64> {
        let points = &self.answered[Self::index(operation)];
        if points.is_empty() {
            return None;
        }
        Self::point_cdf(points, seconds)
    }

    /// Point P(a resting order has left the book within `seconds` of its
    /// first Cancel's cut, refused Cancels sent again) (`cancel_gone`).
    /// None before the first answered Cancel.
    pub fn cancel_gone_point(&self, seconds: f64) -> Option<f64> {
        Self::point_cdf(self.cancel_gone.as_ref()?, seconds)
    }

    /// `cancel_gone_point` over a random time, as `confirmed_point_over`.
    pub fn cancel_gone_point_over(&self, reached: &dyn Fn(f64) -> f64) -> Option<f64> {
        self.cancel_gone.as_ref().map(|points| Self::point_cdf_over(points, reached))
    }

    /// Point P(the venue terminated an amendment and answered within
    /// `seconds` of the cut) (#407 K2). None before the first answered
    /// amendment; zero everywhere when none was terminated.
    pub fn terminated_point(&self, seconds: f64) -> Option<f64> {
        Self::point_cdf(self.amend_terminated.as_ref()?, seconds)
    }

    /// The largest number of retained points of one law: the work of a
    /// pass over a law.
    pub fn points(&self) -> usize {
        self.laws().map(Vec::len).max().unwrap_or(0)
    }

    pub fn validate(&self) -> Result<()> {
        let share = |share: Option<f64>| share.is_none_or(|share| (0.0..=1.0).contains(&share));
        if self.basis.iter().any(|basis| !(basis.hazard_ratio.is_finite() && basis.hazard_ratio > 0.0)
            || !share(basis.rejection_share) || !share(basis.termination_share)
            || basis.rejection_share.unwrap_or(0.0) + basis.termination_share.unwrap_or(0.0) > 1.0)
        {
            return Err("invalid command law basis".into());
        }
        if (0..3).any(|operation| !self.basis[operation].outcome_share_known
            && (!self.operations[operation].is_empty() || self.rejected[operation].is_some()))
        {
            return Err("command outcome law published without its shares".into());
        }
        for points in self.laws() {
            for point in points {
                if !point.seconds.is_finite() || point.seconds < 0.0 || !(0.0..=1.0).contains(&point.point) {
                    return Err("confirmation latency point outside its support".into());
                }
                // The added mass lies in [0, seconds]: its mean does, and
                // its variance is at most c(seconds − c), within the
                // rounding of the sums it was formed from.
                let slack = 64.0 * f64::EPSILON * point.seconds.max(f64::MIN_POSITIVE);
                if !(point.mean_seconds >= -slack && point.mean_seconds <= point.seconds + slack)
                    || !(point.variance >= 0.0
                        && point.variance <= point.mean_seconds.max(0.0) * (point.seconds - point.mean_seconds).max(0.0) + slack * point.seconds)
                {
                    return Err("confirmation latency point's mean or variance outside its mass's support".into());
                }
            }
            if points.windows(2).any(|pair| pair[0].seconds >= pair[1].seconds || pair[0].point > pair[1].point) {
                return Err("confirmation latency law is unsorted or not monotone".into());
            }
        }
        // The outcomes of one operation are disjoint answers of the same
        // commands: their incidences sum to at most one at every time.
        for operation in 0..3 {
            let terminated = if operation == 2 { self.amend_terminated.as_deref() } else { None };
            let laws = [Some(self.operations[operation].as_slice()), terminated, self.rejected[operation].as_deref()];
            let ends: f64 = laws.iter().flatten().map(|points| points.last().map_or(0.0, |point| point.point)).sum();
            if ends > 1.0 + f64::EPSILON * 4.0 {
                return Err("command outcome incidences exceed one".into());
            }
        }
        if self.request_timeout_seconds.is_some_and(|seconds| !(seconds.is_finite() && seconds > 0.0)) {
            return Err("command request timeout is not a positive time".into());
        }
        if self.thinning.iter().chain(&self.resolution).chain(&self.direct_thinning).chain(&self.direct_resolution)
            .any(|error| !(0.0..=1.0).contains(error))
        {
            return Err("confirmation latency discretization outside the unit interval".into());
        }
        if self.answered_tail_seconds.iter().flatten().any(|seconds| !(seconds.is_finite() && *seconds >= 0.0)) {
            return Err("command settlement tail is not a time".into());
        }
        Ok(())
    }
}

impl ExecutionLaw {
    /// Keep a validated law installed when fresh evidence leaves its execution
    /// parameters and applicability unchanged.
    pub fn same_execution_parameters(&self, other: &Self) -> bool {
        self.queue_removal.as_ref().map(|law| (law.per_lot_second, law.ahead_odds))
            == other.queue_removal.as_ref().map(|law| (law.per_lot_second, law.ahead_odds))
            && self.same_command_parameters(other)
            && self.evidence.touch_shifts == other.evidence.touch_shifts
            && self.evidence.touch_shift_up == other.evidence.touch_shift_up
            && self.evidence.touch_exposure_seconds == other.evidence.touch_exposure_seconds
    }

    /// The laws that change only with own orders: the command laws (their
    /// shares are in `ConfirmationLatencyLaw::basis`), fill-price residual,
    /// and booked-fee correction.
    pub fn same_command_parameters(&self, other: &Self) -> bool {
        self.queue_removal.as_ref().map(|law| &law.evidence.entry_cohorts)
            == other.queue_removal.as_ref().map(|law| &law.evidence.entry_cohorts)
            && self.fill_price_residual == other.fill_price_residual
            && self.fee_residual == other.fee_residual
            && self.confirmation_latency == other.confirmation_latency
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(removal) = &self.queue_removal {
            removal.validate()?;
        }
        if let Some(latency) = &self.confirmation_latency {
            latency.validate()?;
        }
        self.fill_price_residual.validate()?;
        self.fee_residual.validate()?;
        if !self.evidence.exposure_seconds.is_finite()
            || self.evidence.exposure_seconds < 0.0
            || !self.evidence.touch_exposure_seconds.is_finite()
            || self.evidence.touch_exposure_seconds < 0.0
        {
            return Err("invalid execution evidence".into());
        }
        self.evidence.through.validate()?;
        Ok(())
    }
}

/// The market states the model was calibrated on. A decision outside it
/// is `Unknown`, never extrapolated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketSupport {
    pub minimum_spread_ticks: i64,
    pub maximum_spread_ticks: i64,
    pub minimum_mark_ticks: i64,
    pub maximum_mark_ticks: i64,
    /// Oldest canonical book, mark or trade the model conditions on.
    pub maximum_market_age_ns: u64,
    pub maximum_order_lots: i64,
    pub maximum_inventory_lots: i64,
}
impl MarketSupport {
    /// The exact Official Marks, in ticks, whose tick floor lies in the
    /// support: the closure [minimum, maximum + 1].
    pub(crate) fn mark_ticks_interval(&self) -> Result<Interval> {
        Interval::new(Interval::from_integer(i128::from(self.minimum_mark_ticks)).lower,
            Interval::from_integer(i128::from(self.maximum_mark_ticks) + 1).upper)
    }

    pub fn validate(&self) -> Result<()> {
        if self.minimum_spread_ticks <= 0
            || self.maximum_spread_ticks < self.minimum_spread_ticks
            || self.minimum_mark_ticks <= 0
            || self.maximum_mark_ticks < self.minimum_mark_ticks
            || self.maximum_market_age_ns == 0
            || self.maximum_order_lots <= 0
            || self.maximum_inventory_lots <= 0
        {
            return Err("invalid market support".into());
        }
        Ok(())
    }
}

/// One released model, identified by its SHA-256 (`Model::sha256`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    /// The identity, computed once per value (never serialized).
    #[serde(skip)]
    sha256_cache: std::sync::OnceLock<String>,
    /// `MarketLaw::basis_sha256` of `market`, computed once per value (never
    /// serialized). Read at every Official-Mark receipt and control check.
    #[serde(skip)]
    basis_sha256_cache: std::sync::OnceLock<String>,
    /// `ControlSnapshot::market_scope` of this model, computed once per value.
    #[serde(skip)]
    market_scope_cache: std::sync::OnceLock<String>,
    pub schema_version: u32,
    /// Fingerprint of the Core contract the model was built for.
    pub contract_sha256: String,
    pub market: MarketLaw,
    pub execution: ExecutionLaw,
    pub support: MarketSupport,
    /// The authorization end T the model was built under (ns).
    pub expires_ns: u64,
    pub built_through: Watermark,
}
impl PartialEq for Model {
    fn eq(&self, other: &Self) -> bool {
        self.schema_version == other.schema_version
            && self.contract_sha256 == other.contract_sha256
            && self.market == other.market
            && self.execution == other.execution
            && self.support == other.support
            && self.expires_ns == other.expires_ns
            && self.built_through == other.built_through
    }
}
impl Model {
    /// Outer lifetime of the structural economic model. Consumers check the
    /// lifetime of any private evidence they actually use.
    pub fn economic_valid_until(&self, now_ns: u64) -> Option<u64> {
        (now_ns < self.expires_ns).then_some(self.expires_ns)
    }

    /// A validated model bounds its component evidence by its publication cut.
    pub fn evidence_covered_by(&self, cut: &Watermark) -> bool {
        cut.covers(&self.built_through)
    }

    /// Compare model evidence already attributed to the same deployment WAL.
    pub fn covers_model_evidence(&self, previous: &Self) -> bool {
        self.built_through.covers(&previous.built_through)
            && self.market.trained_through.covers(&previous.market.trained_through)
            && self.execution.evidence.through.covers(&previous.execution.evidence.through)
    }

    /// Whether the two models state the same economic law: the same market
    /// parameters on the same memory basis, the same execution parameters,
    /// support, contract and authorization end. They may differ in their
    /// evidence cuts (built, trained, scored through), their market memory
    /// initialization and their execution evidence counts, none of which a
    /// decision on an installed memory reads.
    pub fn same_economic_law(&self, other: &Self) -> bool {
        self.schema_version == other.schema_version
            && self.contract_sha256 == other.contract_sha256
            && self.expires_ns == other.expires_ns
            && self.support == other.support
            && self.market.parameters_sha256 == other.market.parameters_sha256
            && self.market.shares_memory_basis(&other.market)
            && self.execution.same_execution_parameters(&other.execution)
    }

    /// Assemble a model; the identity is computed on first use.
    pub fn new(
        contract_sha256: String,
        market: MarketLaw,
        execution: ExecutionLaw,
        support: MarketSupport,
        expires_ns: u64,
        built_through: Watermark,
    ) -> Self {
        Self {
            sha256_cache: std::sync::OnceLock::new(),
            basis_sha256_cache: std::sync::OnceLock::new(),
            market_scope_cache: std::sync::OnceLock::new(),
            schema_version: MODEL_SCHEMA_VERSION,
            contract_sha256,
            market,
            execution,
            support,
            expires_ns,
            built_through,
        }
    }
    pub fn validate(&self) -> Result<()> {
        let schema_supported = self.schema_version == MODEL_SCHEMA_VERSION
            || (self.schema_version == 41 && self.execution.fee_residual.schedule.is_none())
            || (self.schema_version == 40 && self.execution.fee_residual.is_zero());
        if !schema_supported || !is_sha256(&self.contract_sha256) {
            return Err("unsupported model schema or contract identity".into());
        }
        if self.schema_version == MODEL_SCHEMA_VERSION
            && self.execution.fee_residual.observations > 0
            && self.execution.fee_residual.schedule.is_none()
        {
            return Err("booked-fee observations lack their official schedule identity".into());
        }
        self.market.validate()?;
        self.execution.validate()?;
        self.support.validate()?;
        self.built_through.validate()?;
        if !self.built_through.covers(&self.market.trained_through)
            || !self.built_through.covers(&self.execution.evidence.through)
            || self.market.qualification.as_ref().is_some_and(|proof| {
                !self.built_through.covers(&proof.scored_through)
            })
        {
            return Err("model evidence follows its publication cut".into());
        }
        if self.market.memory_initialization_bound.as_ref().is_some_and(|bound| {
            !self.built_through.covers(&bound.through)
        }) {
            return Err("model residual bound follows its publication cut".into());
        }
        if self.market.memory_initialization.as_ref().is_some_and(|initialization| {
            !self.built_through.covers(&initialization.through)
        }) {
            return Err("model memory initialization follows its publication cut".into());
        }
        if self.expires_ns <= self.market.time_origin_ns {
            return Err("model authorization end precedes its clock origin".into());
        }
        Ok(())
    }
    /// The model with its journal encoding, serialized once: its identity
    /// (`sha256`) is the digest of that same text and is kept with it.
    pub fn encoded(self: std::sync::Arc<Self>) -> Result<crate::engine::Encoded<Self>> {
        let encoded = crate::engine::Encoded::of(self)?;
        let _ = encoded.sha256_cache.set(encoded.sha256());
        Ok(encoded)
    }
    pub fn sha256(&self) -> Result<String> {
        if let Some(cached) = self.sha256_cache.get() {
            return Ok(cached.clone());
        }
        let hash = crate::joint::controller::fingerprint(self)?;
        let _ = self.sha256_cache.set(hash.clone());
        Ok(hash)
    }
    /// `self.market.basis_sha256()`, cached like `sha256`: the same digest.
    pub fn market_basis_sha256(&self) -> Result<String> {
        if let Some(cached) = self.basis_sha256_cache.get() {
            return Ok(cached.clone());
        }
        let hash = self.market.basis_sha256()?;
        let _ = self.basis_sha256_cache.set(hash.clone());
        Ok(hash)
    }
    /// `ControlSnapshot::market_scope(self)`, cached like `sha256`.
    pub(crate) fn market_scope_sha256(&self, compute: impl FnOnce() -> Result<String>) -> Result<String> {
        if let Some(cached) = self.market_scope_cache.get() {
            return Ok(cached.clone());
        }
        let hash = compute()?;
        let _ = self.market_scope_cache.set(hash.clone());
        Ok(hash)
    }
    pub fn model_time(&self, at_ns: u64) -> Result<f64> {
        self.market.model_time(at_ns)
    }
}
