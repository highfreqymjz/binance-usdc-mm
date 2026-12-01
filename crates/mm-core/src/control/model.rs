//! The released model: the public market law, the own-execution law and the
//! market support they were calibrated on. A model is data the Learner
//! publishes and the Trader installs; it authorizes no send by itself.
use super::{fill::{FillCell, FillCellKey}, interval::Interval};
use crate::Result;
use crate::joint::hawkes::{EventKind, Memory, Parameters};
use serde::{Deserialize, Serialize};

/// Format of [`Model`].
pub const MODEL_SCHEMA_VERSION: u32 = 32;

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
                || !q.count_calibration.is_calibrated()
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

pub const COMMAND_NON_FILL_OUTCOMES: usize = 5;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionQualification {
    pub qualified_at_ns: u64,
    pub valid_until_ns: u64,
    pub market_basis_sha256: String,
    pub trained_through: Watermark,
    pub first_scored_attempt: Watermark,
    pub scored_through: Watermark,
    pub command_effects: Vec<CommandEffectCell>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandEffectKey {
    pub operation: CommandOperation,
    pub geometry: CommandGeometry,
    /// The sorted price and quantity geometry of the other confirmed orders.
    /// An empty order set has its own digest.
    pub concurrent_orders_sha256: [u8; 32],
    pub event: super::kernel::EventTag,
    pub start_ns: u64,
    pub end_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandEffectCell {
    pub key: CommandEffectKey,
    pub valid_until_ns: u64,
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

impl CommandFillShape {
    fn covered_by(self, key: CommandEffectKey) -> bool {
        if self.lots <= 0 || !matches!(self.mark_direction, -1..=1) {
            return false;
        }
        let prior_lots = self.prior_generation_lots.unwrap_or(0);
        if self.prior_generation_lots.is_some_and(|lots| lots <= 0 || lots >= self.lots)
            || (prior_lots > 0 && !self.amended_generation)
        {
            return false;
        }
        let quote = if self.amended_generation {
            if key.operation != CommandOperation::Amend
                || !key.geometry.previous.is_some_and(|old| prior_lots < old.remaining_lots)
            {
                return false;
            }
            key.geometry.requested
        } else {
            key.geometry.previous.or(key.geometry.requested)
        };
        quote.is_some_and(|quote| self.lots <= quote.remaining_lots
            && (self.terminal || self.lots < quote.remaining_lots))
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandQuote {
    pub side: i8,
    pub passive_offset_ticks: i64,
    pub remaining_lots: i64,
}

impl CommandQuote {
    pub fn concurrent_order_geometry(mut quotes: Vec<Self>) -> [u8; 32] {
        use sha2::{Digest, Sha256};

        quotes.sort_unstable();
        let mut hash = Sha256::new();
        for quote in quotes {
            hash.update(quote.side.to_be_bytes());
            hash.update(quote.passive_offset_ticks.to_be_bytes());
            hash.update(quote.remaining_lots.to_be_bytes());
        }
        hash.finalize().into()
    }

    pub fn at_touch(order: &super::kernel::KernelOrder, touch: &super::market::Touch) -> Result<Self> {
        Self::from_ticks(order.side, order.price_ticks, order.remaining_lots, touch)
    }

    pub fn from_ticks(side: i8, price_ticks: i64, remaining_lots: i64, touch: &super::market::Touch) -> Result<Self> {
        if price_ticks <= 0 || remaining_lots <= 0 {
            return Err("invalid command quote price or quantity".into());
        }
        let passive_offset_ticks = match side {
            1 => touch.bid_ticks.checked_sub(price_ticks),
            -1 => price_ticks.checked_sub(touch.ask_ticks),
            _ => return Err("invalid command quote side".into()),
        }.ok_or("command quote offset overflow")?;
        Ok(Self { side, passive_offset_ticks, remaining_lots })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandGeometry {
    pub spread_ticks: i64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub previous: Option<CommandQuote>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub requested: Option<CommandQuote>,
}

impl CommandGeometry {
    pub fn at_touch(
        touch: &super::market::Touch,
        previous: Option<&super::kernel::KernelOrder>,
        requested: Option<&super::kernel::KernelOrder>,
    ) -> Result<Self> {
        Ok(Self {
            spread_ticks: touch.spread_ticks(),
            previous: previous.map(|order| CommandQuote::at_touch(order, touch)).transpose()?,
            requested: requested.map(|order| CommandQuote::at_touch(order, touch)).transpose()?,
        })
    }

    fn validate(self, operation: CommandOperation) -> Result<()> {
        let shape_matches = match (operation, self.previous, self.requested) {
            (CommandOperation::Post, None, Some(_)) | (CommandOperation::Cancel, Some(_), None) => true,
            (CommandOperation::Amend, Some(old), Some(new)) => old.side == new.side,
            _ => false,
        };
        if self.spread_ticks <= 0 || !shape_matches
            || self.previous.into_iter().chain(self.requested)
                .any(|quote| !matches!(quote.side, -1 | 1) || quote.remaining_lots <= 0)
        {
            return Err("invalid command geometry".into());
        }
        Ok(())
    }
}

/// The own-execution law (final design §5): what the public aggressor
/// stream does to an own passive order, as far as real own-order
/// lifecycles identify it. Every unidentified quantity keeps its full
/// support as an interval; nothing here is a default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionLaw {
    /// Share of the aggregate quantity at an own order's price that served
    /// the queue ahead of it and then the order: [0, 1] while unidentified.
    pub service_fraction: Interval,
    /// Chronologically scored joint execution/Mark cells, sorted by key.
    pub fill_cells: Vec<FillCell>,
    /// Hazard (1/s) of an observable best bid (0) or best ask (1) change.
    pub touch_shift_rates: [Interval; 2],
    /// Share of those shifts that improve the touch (a better-priced
    /// arrival) rather than remove it.
    pub touch_shift_up_fraction: [Interval; 2],
    /// Forward evidence qualifying service and conditional command effects.
    #[serde(deserialize_with = "required_execution_qualification")]
    pub qualification: Option<ExecutionQualification>,
    /// Enclosure of the share of own Maker attempts the venue rejected,
    /// pooled over geometries: the structural command law's rejection mass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_rejection: Option<Interval>,
    /// Measured decision-to-confirmation latency of accepted commands: the
    /// structural command law's probability that a command is effective at
    /// the venue by a review row.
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

    pub fn validate(&self) -> Result<()> {
        if let Some(share) = self.amend_termination {
            share.validate()?;
            if share.lower < 0.0 || share.upper > 1.0 {
                return Err("amend termination share outside the unit interval".into());
            }
        }
        for points in &self.operations {
            for point in points {
                point.confirmed.validate()?;
                if !point.seconds.is_finite() || point.seconds < 0.0
                    || point.confirmed.lower < 0.0 || point.confirmed.upper > 1.0
                {
                    return Err("confirmation latency point outside its support".into());
                }
            }
            if points.windows(2).any(|pair| pair[0].seconds >= pair[1].seconds
                || pair[0].confirmed.lower > pair[1].confirmed.lower
                || pair[0].confirmed.upper > pair[1].confirmed.upper)
            {
                return Err("confirmation latency law is unsorted or not monotone".into());
            }
        }
        Ok(())
    }
}

fn required_execution_qualification<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<ExecutionQualification>, D::Error> {
    Option::deserialize(deserializer)
}

impl ExecutionLaw {
    /// Keep a validated law installed when fresh evidence leaves its execution
    /// parameters and applicability unchanged.
    pub fn same_execution_parameters(&self, other: &Self) -> bool {
        self.service_fraction == other.service_fraction
            && self.touch_shift_rates == other.touch_shift_rates
            && self.touch_shift_up_fraction == other.touch_shift_up_fraction
            && self.qualification == other.qualification
            && self.post_rejection == other.post_rejection
            && self.confirmation_latency == other.confirmation_latency
            && self.fill_cells.len() == other.fill_cells.len()
            && self.fill_cells.iter().zip(&other.fill_cells)
                .all(|(cell, other)| cell.same_calibration(other))
    }

    pub fn has_live_fill_evidence(&self, now_ns: u64) -> bool {
        self.fill_cells.iter().any(|cell| now_ns < cell.valid_until_ns
            && (!cell.shared_service || !cell.joint_service_features.is_empty()))
    }

    /// Prefer qualified conditional price/Mark evidence. The shared FIFO
    /// correction remains usable for other quantities and queue geometries.
    pub fn fill_cell(&self, key: FillCellKey, now_ns: u64) -> Option<&FillCell> {
        self.current_fill_cell(false, key, now_ns).or_else(|| self.shared_fill_cell(key, now_ns))
    }

    fn current_fill_cell(&self, shared: bool, key: FillCellKey, now_ns: u64) -> Option<&FillCell> {
        let index = self.fill_cells.binary_search_by_key(
            &(shared, key), |cell| (cell.shared_service, cell.key),
        ).ok()?;
        self.fill_cells.get(index).filter(|cell| now_ns < cell.valid_until_ns)
    }

    pub(super) fn shared_fill_cell(&self, key: FillCellKey, now_ns: u64) -> Option<&FillCell> {
        self.current_fill_cell(true, key.service_key(), now_ns).filter(|cell| cell.service_applies(key))
    }

    pub(super) fn fill_service_rate(&self, key: FillCellKey, now_ns: u64) -> Option<Interval> {
        self.shared_fill_cell(key, now_ns)?.fill_rate_log_multiplier
    }

    pub fn qualified_at(&self, now_ns: u64) -> bool {
        self.qualification.as_ref().is_some_and(|proof| {
            (proof.qualified_at_ns..proof.valid_until_ns).contains(&now_ns)
        })
    }

    pub fn validate(&self) -> Result<()> {
        self.service_fraction.validate()?;
        if let Some(rejection) = self.post_rejection {
            rejection.validate()?;
            if rejection.lower < 0.0 || rejection.upper > 1.0 {
                return Err("post rejection outside the unit interval".into());
            }
        }
        if let Some(latency) = &self.confirmation_latency {
            latency.validate()?;
        }
        if self.service_fraction.lower < 0.0
            || self.service_fraction.upper > 1.0
        {
            return Err("execution law outside its support".into());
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
        if self.fill_cells.windows(2).any(|cells| {
            (cells[0].shared_service, cells[0].key) >= (cells[1].shared_service, cells[1].key)
        }) {
            return Err("conditional Maker fill cells have mixed attribution versions, are duplicated or are unsorted".into());
        }
        for cell in &self.fill_cells {
            cell.validate(&self.evidence.through)?;
        }
        if let Some(proof) = &self.qualification {
            proof.trained_through.validate()?;
            proof.first_scored_attempt.validate()?;
            proof.scored_through.validate()?;
            if proof.qualified_at_ns >= proof.valid_until_ns
                || !is_sha256(&proof.market_basis_sha256)
                || proof.trained_through.sequence == 0
                || proof.first_scored_attempt.sequence <= proof.trained_through.sequence
                || proof.first_scored_attempt.sequence >= proof.scored_through.sequence
                || proof.scored_through.sequence > self.evidence.through.sequence
                || (proof.scored_through.sequence == self.evidence.through.sequence
                    && proof.scored_through != self.evidence.through)
            {
                return Err("invalid execution qualification".into());
            }
            if proof.command_effects.is_empty()
                || proof.command_effects.windows(2).any(|cells| cells[0].key >= cells[1].key)
            {
                return Err("command effect cells are empty, duplicated or unsorted".into());
            }
            if proof.command_effects.iter().map(|cell| cell.valid_until_ns).max() != Some(proof.valid_until_ns) {
                return Err("execution horizon differs from its command cells".into());
            }
            for cell in &proof.command_effects {
                if cell.valid_until_ns <= proof.qualified_at_ns {
                    return Err("invalid command cell evidence horizon".into());
                }
                let key = cell.key;
                key.geometry.validate(key.operation)?;
                use super::kernel::EventTag;
                let valid_row = match key.event {
                    EventTag::Horizon => key.start_ns == key.end_ns,
                    EventTag::TouchShift { side: -1 | 1, .. }
                    | EventTag::AggregateTrade { aggressor: -1 | 1 } => key.start_ns < key.end_ns,
                    _ => false,
                };
                if key.end_ns == 0 || !valid_row
                    || (key.operation != CommandOperation::Amend && cell.probabilities[2].upper != 0.0)
                {
                    return Err("invalid conditional command effect row".into());
                }
                if (key.operation != CommandOperation::Cancel && cell.probabilities[0].upper != 0.0)
                    || (key.operation != CommandOperation::Post && cell.probabilities[1].upper != 0.0)
                {
                    return Err("uncertified active-order zero-fill probability".into());
                }
                if cell.settled_fills.windows(2).any(|pair| pair[0].shape >= pair[1].shape)
                    || cell.settled_fills.iter().any(|fill| {
                        !fill.shape.covered_by(key) || fill.fee_rounding_scale > 18
                    })
                {
                    return Err("invalid settled command fill support".into());
                }
                let mut probabilities = cell.probabilities.to_vec();
                probabilities.extend(cell.settled_fills.iter().map(|fill| fill.probability));
                super::interval::nominal_probabilities(&probabilities)?;
            }
        }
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
    pub(crate) fn mark_ticks_interval(&self) -> Result<Interval> {
        Interval::new(Interval::from_integer(i128::from(self.minimum_mark_ticks)).lower,
            Interval::from_integer(i128::from(self.maximum_mark_ticks)).upper)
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
        if !self.execution.fill_cells.is_empty() || self.execution.qualification.is_some() {
            let market_basis_sha256 = self.market.basis_sha256()?;
            if self.execution.fill_cells.iter().any(|cell| {
                cell.market_basis_sha256 != market_basis_sha256
                    || cell.valid_until_ns > self.expires_ns
                    || !self.built_through.covers(&cell.scored_through)
            }) {
                return Err("conditional Maker fill law is outside model scope".into());
            }
            if let Some(proof) = &self.execution.qualification
                && (proof.market_basis_sha256 != market_basis_sha256
                    || proof.qualified_at_ns < self.market.time_origin_ns
                    || proof.valid_until_ns > self.expires_ns
                    || !self.built_through.covers(&proof.scored_through))
            {
                return Err("execution qualification is outside model scope".into());
            }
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
