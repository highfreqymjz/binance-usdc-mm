//! The released model: the public market law, the own-execution law and the
//! market support they were calibrated on. A model is data the Learner
//! publishes and the Trader installs; it authorizes no send by itself.
use super::interval::Interval;
use crate::Result;
use crate::joint::hawkes::{EventKind, Memory, Parameters};
use serde::{Deserialize, Serialize};

/// Format of [`Model`].
pub const MODEL_SCHEMA_VERSION: u32 = 36;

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
    pub count_calibration: crate::joint::hawkes::batch::CountCalibration,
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
                || q.count_calibration.channels.len() != self.parameters.channels.len()
                || q.count_calibration.channels.iter().try_fold(0u64, |total, channel| {
                    total.checked_add(u64::try_from(channel.observed_marks).ok()?)
                }) != Some(q.events)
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueRemovalEvidence {
    /// Identifiable removed lots at the best bid and ask, and the displayed
    /// lot-seconds they were counted on.
    pub removed_lots: [f64; 2],
    pub lot_seconds: [f64; 2],
    /// Own resting generations whose label matured: those a fill reached
    /// and those that ended unreached (left-censored).
    pub reached_generations: u64,
    pub unreached_generations: u64,
    /// Generations with removal information (a positive expected count and
    /// slope), and the weighted least-squares sums of θ = ln ω over them:
    /// Σ s·y/μ and Σ s²/μ (`QueueRemovalCalibration` in the Learner).
    pub informative_generations: u64,
    pub odds_score: f64,
    pub odds_information: f64,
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
        Ok(())
    }
}

pub const COMMAND_NON_FILL_OUTCOMES: usize = 5;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandEffectCell {
    /// Terminal Cancel, terminal rejection of a Post, amend cancelled,
    /// result outstanding, and unresolved.
    pub probabilities: [Interval; COMMAND_NON_FILL_OUTCOMES],
    pub settled_fills: Vec<CommandFillOutcome>,
}

impl CommandEffectCell {
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandFillShape {
    /// Total settled fill across the command's referenced order identity.
    pub lots: i64,
    pub terminal: bool,
    pub amended_generation: bool,
    /// Portion of the total executed on the old generation of a confirmed amend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_generation_lots: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandFillOutcome {
    pub shape: CommandFillShape,
    pub probability: Interval,
    pub maker_fee_millibp: i64,
    pub fee_rounding_scale: u8,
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
    /// Measured decision-to-confirmation latency of accepted commands. A
    /// command takes effect at the venue before its receipt returns, so this
    /// bounds the probability that it is effective by a review row from
    /// below only; it gives no upper bound on the effect time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_latency: Option<ConfirmationLatencyLaw>,
    pub evidence: ExecutionEvidence,
}

/// One retained point of a command's answer-time law.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmationLatencyPoint {
    /// Seconds from the decision cut to the received venue answer.
    pub seconds: f64,
    /// The empirical CDF at `seconds`: the share of all attempts of the
    /// operation answered within it (#407 K2 point command law).
    pub point: f64,
}

/// The time from a decision cut to the received answer of a command, for
/// Post, Cancel and Amend, and of the amendments the venue terminated: each
/// the empirical CDF over every attempted decision command (rejected,
/// abandoned or untimed attempts count as never answered), published as a
/// step law on its own sampling resolution. With n attempts the empirical
/// CDF resolves no finer than its sampling error, of order 1/√n, so the
/// Learner keeps the answered times at the CDF levels i/⌈√n⌉ (and the last
/// answered time): about √n points. The published law is the empirical CDF
/// at those times held to the next one; `discretization` is, per law, the
/// largest share of attempts answered strictly between two retained times
/// (or before the first), so sup |published − empirical| ≤ that value.
/// The retained points describe receipt times. For a confirmed command the
/// receipt bounds when the venue applied it, but does not identify that time.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmationLatencyLaw {
    /// Post, Cancel and Amend, each sorted by strictly increasing time;
    /// empty without attempts of the operation.
    pub operations: [Vec<ConfirmationLatencyPoint>; 3],
    /// Amendments the venue terminated instead of amending: the empirical
    /// CDF of their answer times over all attempted decision amendments.
    /// Empty when none was terminated (its CDF is zero).
    pub amend_terminated: Vec<ConfirmationLatencyPoint>,
    /// sup |published − empirical CDF| of Post, Cancel, Amend and the
    /// terminated amendments.
    pub discretization: [f64; 4],
    /// Received definitive Post answers, including rejections. A missing
    /// timestamp contributes to unresolved mass in this projection.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub post_answers: Vec<ConfirmationLatencyPoint>,
    /// Largest share of Post answers omitted between retained clock points.
    #[serde(default, skip_serializing_if = "zero_latency_error")]
    pub post_answer_discretization: f64,
    /// Received rejected Post answers, over the same cohort as
    /// `post_answers`. None identifies an older release without this split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_rejected_answers: Option<Vec<ConfirmationLatencyPoint>>,
    #[serde(default, skip_serializing_if = "zero_latency_error")]
    pub post_rejected_answer_discretization: f64,
    /// Accepted, rejected, and abandoned without a definitive outcome,
    /// using the same retained decision attempts as the Post receipt CDFs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_outcomes: Option<[u64; 3]>,
    /// Rejected Post answers by rule class in the same retained cohort.
    /// Order is GTX-crossing (-5022), other classified rule, and missing
    /// rule. Only the first class may use the GTX/book-event structural
    /// bound. Missing rules retain the venue-wide support.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_rejection_rules: Option<[u64; 3]>,
    /// Empirical RTT on the write driver's clock-check channel. Used as a
    /// structural answer-clock proxy before own Post evidence exists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order_channel_answers: Vec<ConfirmationLatencyPoint>,
    #[serde(default, skip_serializing_if = "zero_latency_error")]
    pub order_channel_answer_discretization: f64,
}

fn zero_latency_error(error: &f64) -> bool {
    *error == 0.0
}

impl ConfirmationLatencyLaw {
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

    /// The times at which the point answer laws of a Cancel and an Amend
    /// step, increasing: an order whose command is in flight stays exposed
    /// to one of them (#407 K6).
    pub fn in_flight_knots(&self) -> Vec<f64> {
        let mut knots: Vec<f64> = self.operations[1].iter().chain(&self.operations[2])
            .chain(&self.amend_terminated).map(|point| point.seconds).collect();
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

    /// E[P(accepted and confirmed within T of the cut)] over a random time
    /// T with P(T ≥ s) = `reached(s)` (#407 K2): the command's answer time
    /// integrated against the time of a review node on the law's own steps.
    /// None when the operation has no retained evidence.
    pub fn confirmed_point_over(&self, operation: CommandOperation, reached: &dyn Fn(f64) -> f64) -> Option<f64> {
        let points = &self.operations[Self::index(operation)];
        (!points.is_empty()).then(|| Self::point_cdf_over(points, reached))
    }

    /// `terminated_point` over a random time, as `confirmed_point_over`.
    pub fn terminated_point_over(&self, reached: &dyn Fn(f64) -> f64) -> f64 {
        Self::point_cdf_over(&self.amend_terminated, reached)
    }

    /// Every time at which a point CDF of this law steps, increasing: the
    /// nodes of an integral against it.
    pub fn step_seconds(&self) -> Vec<f64> {
        let mut seconds: Vec<f64> = self.operations.iter().chain(std::iter::once(&self.amend_terminated))
            .chain(&self.post_rejected_answers)
            .flatten().map(|point| point.seconds).filter(|seconds| seconds.is_finite()).collect();
        seconds.sort_by(f64::total_cmp);
        seconds.dedup();
        seconds
    }

    /// Point P(accepted and confirmed within `seconds` of the cut) (#407
    /// K2), O(log points). None without retained evidence of the operation.
    pub fn confirmed_point(&self, operation: CommandOperation, seconds: f64) -> Option<f64> {
        let points = &self.operations[Self::index(operation)];
        if points.is_empty() {
            return None;
        }
        Self::point_cdf(points, seconds)
    }

    /// Lower empirical CDF of definitive Post answers, including refusals.
    /// Before own timed data, the same-channel RTT is a structural proxy.
    pub fn post_answered_point(&self, seconds: f64) -> Option<f64> {
        if let Some(rejected) = &self.post_rejected_answers {
            // Both projections only lose mass between their own retained
            // times, so either lower empirical CDF is valid.
            let all = Self::point_cdf(&self.post_answers, seconds)?;
            let split = Self::point_cdf(&self.operations[0], seconds)?
                + Self::point_cdf(rejected, seconds)?;
            return Some(all.max(split.min(1.0)));
        }
        if !self.post_answers.is_empty() {
            return Self::point_cdf(&self.post_answers, seconds);
        }
        if !self.operations[0].is_empty() {
            return self.confirmed_point(CommandOperation::Post, seconds);
        }
        if self.order_channel_answers.is_empty() {
            return None;
        }
        Self::point_cdf(&self.order_channel_answers, seconds)
    }

    /// Rejection frequency support in the retained decision cohort. Untimed
    /// definitive outcomes count here, but abandoned commands can lie on
    /// either side of the interval.
    pub(super) fn post_rejection_interval(&self) -> Option<Interval> {
        let [accepted, rejected, unresolved] = self.post_outcomes?;
        let total = accepted.checked_add(rejected)?.checked_add(unresolved)?;
        let rejected_or_unresolved = rejected.checked_add(unresolved)?;
        (total > 0).then(|| Interval {
            lower: rejected as f64 / total as f64,
            upper: rejected_or_unresolved as f64 / total as f64,
        })
    }

    pub(super) fn post_rejected_point(&self, seconds: f64) -> Option<f64> {
        Self::point_cdf(self.post_rejected_answers.as_deref()?, seconds)
    }

    pub(super) fn post_rejected_point_over(&self, reached: &dyn Fn(f64) -> f64) -> Option<f64> {
        Some(Self::point_cdf_over(self.post_rejected_answers.as_deref()?, reached))
    }

    /// Point P(the venue terminated an amendment and answered within
    /// `seconds` of the cut) (#407 K2), zero when none was terminated.
    pub fn terminated_point(&self, seconds: f64) -> Option<f64> {
        Self::point_cdf(&self.amend_terminated, seconds)
    }

    /// The largest number of retained points of one law: the work of a
    /// pass over a law.
    pub fn points(&self) -> usize {
        self.operations.iter().chain(std::iter::once(&self.amend_terminated))
            .chain(&self.post_rejected_answers).map(Vec::len).max().unwrap_or(0)
    }

    pub fn validate(&self) -> Result<()> {
        if self.post_outcomes.is_some() && (self.post_rejected_answers.is_none() || self.post_rejection_interval().is_none()) {
            return Err("Post outcome cohort lacks its rejection clock or valid counts".into());
        }
        match (self.post_outcomes, self.post_rejection_rules) {
            (Some([_, rejected, _]), Some([gtx, other, unclassified]))
                if gtx.checked_add(other).and_then(|sum| sum.checked_add(unclassified)) == Some(rejected) => {}
            (None, None) => {}
            _ => return Err("Post rejection rule classes disagree with the outcome cohort".into()),
        }
        for points in self.operations.iter().chain([
            &self.amend_terminated, &self.post_answers, &self.order_channel_answers,
        ]).chain(&self.post_rejected_answers) {
            for point in points {
                if !point.seconds.is_finite() || point.seconds < 0.0 || !(0.0..=1.0).contains(&point.point) {
                    return Err("confirmation latency point outside its support".into());
                }
            }
            if points.windows(2).any(|pair| pair[0].seconds >= pair[1].seconds || pair[0].point > pair[1].point) {
                return Err("confirmation latency law is unsorted or not monotone".into());
            }
        }
        if let Some([accepted, rejected, unresolved]) = self.post_outcomes {
            let total = (accepted as u128 + rejected as u128 + unresolved as u128) as f64;
            let last = |points: &[ConfirmationLatencyPoint]| points.last().map_or(0.0, |point| point.point);
            let accepted_receipts = last(&self.operations[0]);
            let rejected_receipts = last(self.post_rejected_answers.as_deref().unwrap_or_default());
            let all_receipts = last(&self.post_answers);
            let tolerance = super::reward::branch_mass_tolerance(2);
            if accepted_receipts > accepted as f64 / total + tolerance
                || rejected_receipts > rejected as f64 / total + tolerance
                || (all_receipts - accepted_receipts - rejected_receipts).abs() > tolerance
            {
                return Err("Post receipt clocks disagree with the outcome cohort".into());
            }
        }
        if self.discretization.iter().any(|error| !(0.0..=1.0).contains(error)) {
            return Err("confirmation latency discretization outside the unit interval".into());
        }
        if [self.post_answer_discretization, self.post_rejected_answer_discretization, self.order_channel_answer_discretization]
            .iter().any(|error| !(0.0..=1.0).contains(error))
        {
            return Err("Post answer discretization outside the unit interval".into());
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

    /// The laws that change only with own orders: the Post rejection share
    /// (its counts) and the command answer laws.
    pub fn same_command_parameters(&self, other: &Self) -> bool {
        self.evidence.attempts == other.evidence.attempts
            && self.evidence.rejections == other.evidence.rejections
            && self.confirmation_latency == other.confirmation_latency
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(removal) = &self.queue_removal {
            removal.validate()?;
        }
        if let Some(latency) = &self.confirmation_latency {
            latency.validate()?;
        }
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
        if self.schema_version != MODEL_SCHEMA_VERSION || !is_sha256(&self.contract_sha256) {
            return Err("unsupported model schema or contract identity".into());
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
    /// Absolute nanoseconds of model time `time`, rounded up.
    pub fn deadline_ns(&self, time: f64) -> Result<u64> {
        if !time.is_finite() || time < 0.0 {
            return Err("invalid model deadline".into());
        }
        let offset = (time * 1e9).ceil();
        if offset > (1u64 << 53) as f64 {
            return Err("model deadline exceeds precision domain".into());
        }
        self.market
            .time_origin_ns
            .checked_add(offset as u64)
            .ok_or_else(|| "model deadline overflow".into())
    }
}
