//! The released model: the public market law, the own-execution law and the
//! market support they were calibrated on. A model is data the Learner
//! publishes and the Trader installs; it authorizes no send by itself.
use super::interval::Interval;
use crate::Result;
use crate::joint::hawkes::{EventKind, Memory, Parameters};
use serde::{Deserialize, Serialize};

/// Format of [`Model`].
pub const MODEL_SCHEMA_VERSION: u32 = 33;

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
    /// Written by releases that estimated a scalar trade share of queue
    /// depletion. Kept so their records still read; nothing consumes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_service: Option<serde_json::Value>,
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
/// Calibration (own orders only): the odds ω that a removed lot is ahead of
/// an own order relative to that uniform allocation, from the removals
/// ahead of own resting generations that their fills and the prints
/// identify. ω = 1 without own evidence: the base law itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueRemovalLaw {
    /// Removals per displayed lot and second at the best bid (0) and the
    /// best ask (1), 1/s.
    pub per_lot_second: [f64; 2],
    /// Odds that a removed lot is ahead of an own order, relative to the
    /// uniform allocation.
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
    /// Removals ahead over those generations (the expected count of the
    /// censored ones) and the count the uniform allocation expects.
    pub ahead_removed_lots: f64,
    pub uniform_ahead_removed_lots: f64,
}

/// The law of the ordinary (non-RPI) quantity of one aggregate trade, in
/// lots (final design §2.1, §6): the public `nq` of the prints of one
/// aggressor side, as frequencies on the quantity bins of the market law
/// installed while they were counted, with a geometric tail past them and a
/// point mass at zero (a print matched only against RPI liquidity). RPI
/// orders are not in the ordinary book, so this, not the total quantity q,
/// is the quantity that the same-price queue of ordinary orders takes. It
/// is the base law of the service an own order's queue receives; that the
/// whole of nq serves its price in priority order is a hypothesis, which
/// the private labels of the queue removal law test jointly with the
/// uniform removal allocation. Prints without `nq` are not in the law.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrdinaryQuantityLaw {
    /// P(nq = 0).
    pub zero: f64,
    /// (lower, upper, probability), lots, increasing and disjoint, lower ≥ 1.
    pub bins: Vec<(i64, i64, f64)>,
    /// P(nq ≥ tail_start) and the success probability of its geometric law.
    pub tail_start: i64,
    pub tail_probability: f64,
    pub tail_success: f64,
    /// Prints counted, and prints left out for lack of `nq`.
    pub prints: u64,
    pub prints_without_ordinary: u64,
}

impl OrdinaryQuantityLaw {
    /// P(nq ≥ threshold): uniform within a bin, geometric past the tail start.
    pub fn tail(&self, threshold: i64) -> f64 {
        if threshold <= 0 {
            return 1.0;
        }
        let mut mass = 0.0;
        for &(lower, upper, probability) in &self.bins {
            let first = threshold.max(lower);
            if first <= upper {
                mass += probability * (upper - first + 1) as f64 / (upper - lower + 1) as f64;
            }
        }
        if self.tail_probability > 0.0 {
            let beyond = threshold.saturating_sub(self.tail_start).max(0);
            mass += self.tail_probability * (1.0 - self.tail_success).powf(beyond as f64);
        }
        mass.clamp(0.0, 1.0)
    }

    pub fn validate(&self) -> Result<()> {
        let mass = self.zero + self.tail_probability + self.bins.iter().map(|bin| bin.2).sum::<f64>();
        if self.prints == 0
            || !(self.zero >= 0.0 && self.tail_probability >= 0.0)
            || !(self.tail_success > 0.0 && self.tail_success <= 1.0)
            || self.tail_start < 1
            || self.bins.iter().any(|&(lower, upper, probability)| lower < 1 || upper < lower
                || upper >= self.tail_start || !(probability >= 0.0))
            || self.bins.windows(2).any(|pair| pair[0].1 >= pair[1].0)
            || !((mass - 1.0).abs() <= (self.bins.len() + 2) as f64 * f64::EPSILON)
        {
            return Err("invalid ordinary quantity law".into());
        }
        Ok(())
    }
}

impl QueueRemovalLaw {
    /// The rate at which one lot ahead of an own order on `side` (+1 a
    /// bid, −1 an ask) leaves without a trade, 1/s.
    pub fn ahead_rate(&self, side: i8) -> f64 {
        self.per_lot_second[usize::from(side < 0)] * self.ahead_odds
    }

    pub fn validate(&self) -> Result<()> {
        let evidence = &self.evidence;
        if self.per_lot_second.iter().any(|rate| !(rate.is_finite() && *rate >= 0.0))
            || !(self.ahead_odds.is_finite() && self.ahead_odds > 0.0)
            || evidence.removed_lots.iter().chain(&evidence.lot_seconds)
                .chain([&evidence.ahead_removed_lots, &evidence.uniform_ahead_removed_lots])
                .any(|value| !(value.is_finite() && *value >= 0.0))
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

pub(super) enum CommandEffect<'a> {
    Applied,
    Rejected,
    OldGenerationTerminated,
    Outstanding,
    Unresolved,
    SettledFill(&'a CommandFillOutcome),
}

impl CommandEffectCell {
    pub(super) fn outcomes(&self) -> impl Iterator<Item = (Interval, CommandEffect<'_>)> {
        self.probabilities.into_iter().zip([
            CommandEffect::Applied,
            CommandEffect::Rejected,
            CommandEffect::OldGenerationTerminated,
            CommandEffect::Outstanding,
            CommandEffect::Unresolved,
        ]).chain(self.settled_fills.iter().map(|fill| {
            (fill.probability, CommandEffect::SettledFill(fill))
        })).filter(|(probability, _)| probability.upper > 0.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandFillShape {
    /// Total settled fill across the command's referenced order identity.
    pub lots: i64,
    pub terminal: bool,
    pub amended_generation: bool,
    /// Sign of the exact official-Mark change from attempt to review.
    pub mark_direction: i8,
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
    /// Written by releases that used a scalar trade share of queue
    /// depletion. Kept so their records still read; nothing consumes them
    /// (final design §14: a [0, 1] share is not a source of point values).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_fraction: Option<Interval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_fraction_point: Option<f64>,
    /// How the queue ahead of an own order leaves without a trade. None
    /// (Unknown) until the public depth has covered exposure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_removal: Option<QueueRemovalLaw>,
    /// The ordinary quantity of one aggregate trade of a seller aggressor
    /// (0, serving bids) and a buyer aggressor (1, serving asks). None
    /// (Unknown) until both sides have prints carrying `nq`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinary_quantity: Option<[OrdinaryQuantityLaw; 2]>,
    /// Hazard (1/s) of an observable best bid (0) or best ask (1) change.
    pub touch_shift_rates: [Interval; 2],
    /// Share of those shifts that improve the touch (a better-priced
    /// arrival) rather than remove it.
    pub touch_shift_up_fraction: [Interval; 2],
    /// Enclosure of the share of own Maker attempts the venue rejected,
    /// pooled over geometries: the structural command law's rejection mass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_rejection: Option<Interval>,
    /// Measured decision-to-confirmation latency of accepted commands. A
    /// command takes effect at the venue before its receipt returns, so this
    /// bounds the probability that it is effective by a review row from
    /// below only; it gives no upper bound on the effect time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_latency: Option<ConfirmationLatencyLaw>,
    pub evidence: ExecutionEvidence,
}

/// One point of a confirmation-time distribution enclosure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmationLatencyPoint {
    /// Seconds from the decision cut to the received venue confirmation.
    pub seconds: f64,
    /// Enclosure of P(accepted and confirmed within `seconds`).
    pub confirmed: Interval,
    /// The empirical CDF itself at `seconds`: the share of all attempts of
    /// the operation answered within it (#407 K2 point command law). None in
    /// a law learned before the point was retained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<f64>,
}

/// Empirical distribution of the time from a decision cut to the received
/// confirmation of an accepted command, for Post, Cancel and Amend. The
/// population is every attempted decision command; rejected, abandoned or
/// untimed commands count as never confirmed. Each point is the empirical
/// CDF at an order statistic widened by a uniform (Dvoretzky-Kiefer-Wolfowitz)
/// band at the Learner's coverage. A venue applies a command before its
/// confirmation is received, so the lower end bounds the probability that the
/// command is effective by that time; the upper end bounds only receipt.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmationLatencyLaw {
    /// Post, Cancel and Amend, each sorted by strictly increasing time.
    pub operations: [Vec<ConfirmationLatencyPoint>; 3],
    /// Share of attempted decision amendments that the venue answered by
    /// terminating the order (amend_cancelled) instead of amending it. The
    /// time of termination is not retained, so this bounds only the
    /// probability that it has happened by a given time from above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amend_termination: Option<Interval>,
    /// Time from the decision cut to the received answer of the amendments
    /// the venue terminated instead of amending: the empirical CDF over all
    /// attempted decision amendments, built like `operations`. A termination
    /// without its answer time counts as not answered. None in a law learned
    /// before termination times were retained (#407 K2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amend_terminated: Option<Vec<ConfirmationLatencyPoint>>,
}

impl ConfirmationLatencyLaw {
    fn index(operation: CommandOperation) -> usize {
        match operation {
            CommandOperation::Post => 0,
            CommandOperation::Cancel => 1,
            CommandOperation::Amend => 2,
        }
    }

    /// Enclosure of P(accepted and confirmed within `seconds` of the cut),
    /// monotone in time: the CDF at an earlier point bounds it below and at
    /// a later point above. Without a point on a side the bound is trivial.
    pub fn confirmed_by(&self, operation: CommandOperation, seconds: f64) -> Interval {
        let points = &self.operations[Self::index(operation)];
        let before = points.partition_point(|point| point.seconds <= seconds);
        let after = points.partition_point(|point| point.seconds < seconds);
        Interval {
            lower: before.checked_sub(1).map_or(0.0, |index| points[index].confirmed.lower),
            upper: points.get(after).map_or(1.0, |point| point.confirmed.upper),
        }
    }

    /// The point CDF of `points` at `seconds`: the empirical CDF at the
    /// latest retained order statistic at or before it, zero before the
    /// first. The Learner keeps only statistics resolved by its uniform band,
    /// so this is the empirical law on that grid. None when the operation has
    /// no retained evidence or a retained point lacks its CDF value.
    fn point_cdf(points: &[ConfirmationLatencyPoint], seconds: f64) -> Option<f64> {
        if points.is_empty() || !(seconds.is_finite() && seconds >= 0.0) {
            return None;
        }
        let before = points.partition_point(|point| point.seconds <= seconds);
        match before.checked_sub(1) {
            Some(index) => points[index].point,
            None => points.iter().all(|point| point.point.is_some()).then_some(0.0),
        }
    }

    /// E[F(T)] of the point CDF F behind `points` at a random time T with
    /// P(T ≥ s) = `reached(s)`: F steps by ΔF_i at its retained times s_i, so
    /// E[F(T)] = Σ_i ΔF_i P(T ≥ s_i). `reached` is read at those times only.
    /// None when the operation has no retained evidence or a point lacks
    /// its CDF value.
    fn point_cdf_over(points: &[ConfirmationLatencyPoint], reached: &dyn Fn(f64) -> f64) -> Option<f64> {
        if points.is_empty() {
            return None;
        }
        let (mut total, mut before) = (0.0, 0.0);
        for point in points {
            let cdf = point.point?;
            total += (cdf - before) * reached(point.seconds);
            before = cdf;
        }
        Some(total)
    }

    /// E[P(accepted and confirmed within T of the cut)] over a random time
    /// T with P(T ≥ s) = `reached(s)` (#407 K2): the command's answer time
    /// integrated against the time of a review node on the law's own steps.
    pub fn confirmed_point_over(&self, operation: CommandOperation, reached: &dyn Fn(f64) -> f64) -> Option<f64> {
        Self::point_cdf_over(&self.operations[Self::index(operation)], reached)
    }

    /// `terminated_point` over a random time, as `confirmed_point_over`.
    pub fn terminated_point_over(&self, reached: &dyn Fn(f64) -> f64) -> Option<f64> {
        let points = self.amend_terminated.as_ref()?;
        if points.is_empty() {
            return Some(0.0);
        }
        Self::point_cdf_over(points, reached)
    }

    /// Every time at which a point CDF of this law steps, increasing: the
    /// nodes of an integral against it.
    pub fn step_seconds(&self) -> Vec<f64> {
        let mut seconds: Vec<f64> = self.operations.iter().chain(self.amend_terminated.as_ref())
            .flatten().map(|point| point.seconds).filter(|seconds| seconds.is_finite()).collect();
        seconds.sort_by(f64::total_cmp);
        seconds.dedup();
        seconds
    }

    /// Point P(accepted and confirmed within `seconds` of the cut) (#407 K2).
    pub fn confirmed_point(&self, operation: CommandOperation, seconds: f64) -> Option<f64> {
        Self::point_cdf(&self.operations[Self::index(operation)], seconds)
    }

    /// Point P(the venue terminated an amendment and answered within
    /// `seconds` of the cut) (#407 K2). An empty retained law means no
    /// amendment was terminated: the CDF is zero everywhere.
    pub fn terminated_point(&self, seconds: f64) -> Option<f64> {
        let points = self.amend_terminated.as_ref()?;
        if points.is_empty() {
            return (seconds.is_finite() && seconds >= 0.0).then_some(0.0);
        }
        Self::point_cdf(points, seconds)
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(share) = self.amend_termination {
            share.validate()?;
            if share.lower < 0.0 || share.upper > 1.0 {
                return Err("amend termination share outside the unit interval".into());
            }
        }
        for points in self.operations.iter().chain(self.amend_terminated.as_ref()) {
            for point in points {
                point.confirmed.validate()?;
                if !point.seconds.is_finite() || point.seconds < 0.0
                    || point.confirmed.lower < 0.0 || point.confirmed.upper > 1.0
                    || point.point.is_some_and(|cdf| !(point.confirmed.lower..=point.confirmed.upper).contains(&cdf))
                {
                    return Err("confirmation latency point outside its support".into());
                }
            }
            if points.windows(2).any(|pair| pair[0].seconds >= pair[1].seconds
                || pair[0].confirmed.lower > pair[1].confirmed.lower
                || pair[0].confirmed.upper > pair[1].confirmed.upper
                || pair[0].point.zip(pair[1].point).is_some_and(|(left, right)| left > right))
            {
                return Err("confirmation latency law is unsorted or not monotone".into());
            }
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
            && self.ordinary_quantity == other.ordinary_quantity
            && self.touch_shift_rates == other.touch_shift_rates
            && self.touch_shift_up_fraction == other.touch_shift_up_fraction
            && self.post_rejection == other.post_rejection
            && self.confirmation_latency == other.confirmation_latency
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(removal) = &self.queue_removal {
            removal.validate()?;
        }
        for law in self.ordinary_quantity.iter().flatten() {
            law.validate()?;
        }
        if let Some(rejection) = self.post_rejection {
            rejection.validate()?;
            if rejection.lower < 0.0 || rejection.upper > 1.0 {
                return Err("post rejection outside the unit interval".into());
            }
        }
        if let Some(latency) = &self.confirmation_latency {
            latency.validate()?;
        }
        for side in 0..2 {
            self.touch_shift_rates[side].validate()?;
            self.touch_shift_up_fraction[side].validate()?;
            if self.touch_shift_rates[side].lower < 0.0
                || self.touch_shift_up_fraction[side].lower < 0.0
                || self.touch_shift_up_fraction[side].upper > 1.0
            {
                return Err("touch shift law outside its support".into());
            }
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
