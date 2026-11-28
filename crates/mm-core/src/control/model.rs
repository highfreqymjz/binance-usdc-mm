//! The released model: the public market law, the own-execution law and the
//! market support they were calibrated on. A model is data the Learner
//! publishes and the Trader installs; it authorizes no send by itself.
use super::interval::Interval;
use crate::Result;
use crate::joint::hawkes::{EventKind, Parameters};
use serde::{Deserialize, Serialize};

/// Format of [`Model`].
pub const MODEL_SCHEMA_VERSION: u32 = 4;

/// A committed Core WAL cut: the sequence and the chain hash at it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Watermark {
    pub sequence: u64,
    pub chain_sha256: String,
}
impl Watermark {
    pub fn validate(&self) -> Result<()> {
        if !is_sha256(&self.chain_sha256) {
            return Err("watermark lacks a chain hash".into());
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
}

/// Prospective evidence of the market law on real observations after it was
/// frozen, as the public Learner scored it against its reference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketQualification {
    pub records: u64,
    pub events: u64,
    pub exposure_seconds: f64,
    /// Mean and standard error of the held-out time-rescaled compensator
    /// increments; absent when no event time could be resolved.
    pub rescaled_mean: Option<(f64, f64)>,
    pub rescaled_samples: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count_calibration: Option<crate::joint::hawkes::batch::CountCalibration>,
    pub candidate_log_likelihood: f64,
    pub reference_log_likelihood: f64,
    pub scored_through: Watermark,
}

/// The public market law: the BTCUSDC aggressor stream as a marked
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
    /// Seconds a memory formed from rest needs on real trades before its
    /// intensities are within the law's qualified error of the memory the
    /// full history would give (a multiple of 1/min β, declared by the Learner).
    pub memory_warmup_seconds: f64,
    pub trained_through: Watermark,
    pub qualification: Option<MarketQualification>,
}
impl MarketLaw {
    pub fn shares_memory_basis(&self, previous: &Self) -> bool {
        self.time_origin_ns == previous.time_origin_ns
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
        if !self.memory_warmup_seconds.is_finite() || self.memory_warmup_seconds < 0.0 {
            return Err("invalid memory warm-up".into());
        }
        if self.parameters.channels[0].weights.len() != self.features.len() {
            return Err("market law weights do not match its covariates".into());
        }
        if self.channel_for_aggressor(1).is_err() || self.channel_for_aggressor(-1).is_err() {
            return Err("market law lacks an aggressor channel".into());
        }
        self.trained_through.validate()?;
        if let Some(q) = &self.qualification {
            q.scored_through.validate()?;
            if !q.exposure_seconds.is_finite()
                || q.exposure_seconds < 0.0
                || !q.candidate_log_likelihood.is_finite()
                || !q.reference_log_likelihood.is_finite()
                || q.count_calibration.as_ref().is_some_and(|counts| {
                    !counts.is_calibrated()
                        || counts.channels.len() != self.parameters.channels.len()
                        || counts.channels.iter().try_fold(0u64, |total, channel| {
                            total.checked_add(u64::try_from(channel.observed_marks).ok()?)
                        }) != Some(q.events)
                })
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionQualification {
    pub qualified_at_ns: u64,
    pub valid_until_ns: u64,
    pub scored_through: Watermark,
    pub command_effects: Vec<CommandEffectCell>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOperation {
    Post,
    Cancel,
    Amend,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandEffectCell {
    pub operation: CommandOperation,
    pub event: super::kernel::EventTag,
    pub time_support_seconds: Interval,
    pub trade_lot_support: Option<(i64, Option<i64>)>,
    pub applied: Interval,
    pub rejected: Interval,
    pub old_generation_terminated: Interval,
    pub unresolved: Interval,
}

impl CommandEffectCell {
    fn validate(&self) -> Result<()> {
        self.time_support_seconds.validate()?;
        use super::kernel::EventTag;
        let valid_event = match (&self.event, self.trade_lot_support) {
            (EventTag::AggregateTrade { aggressor }, Some((first, last))) => {
                matches!(*aggressor, -1 | 1) && first > 0 && last.is_none_or(|last| last >= first)
            }
            (EventTag::TouchShift { side, .. }, None) => matches!(*side, -1 | 1),
            (EventTag::Horizon, None) => {
                self.time_support_seconds.lower == self.time_support_seconds.upper
            }
            _ => false,
        };
        let mut mass = Interval::point(0.0);
        let probabilities = [
            self.applied, self.rejected, self.old_generation_terminated, self.unresolved,
        ];
        for probability in probabilities {
            probability.validate()?;
            if probability.lower < 0.0 || probability.upper > 1.0 {
                return Err("invalid command outcome probability".into());
            }
            mass = mass.add(probability)?;
        }
        if !valid_event || !mass.contains(1.0) || self.time_support_seconds.lower < 0.0
            || (self.operation != CommandOperation::Amend && self.old_generation_terminated.upper > 0.0)
        {
            return Err("invalid conditional command effect support".into());
        }
        if probabilities.iter().filter(|probability| probability.upper > 0.0)
            .all(|probability| probability.lower == 0.0 && probability.upper == 1.0)
        {
            return Err("conditional command effect has no probability evidence".into());
        }
        Ok(())
    }

    fn matches(&self, operation: CommandOperation, row: &super::kernel::StepRow) -> bool {
        self.operation == operation
            && self.event == row.event
            && self.time_support_seconds == row.time_support_seconds
            && self.trade_lot_support == row.trade_lot_support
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
    /// Hazard (1/s) of an observable best bid (0) or best ask (1) change.
    pub touch_shift_rates: [Interval; 2],
    /// Share of those shifts that improve the touch (a better-priced
    /// arrival) rather than remove it.
    pub touch_shift_up_fraction: [Interval; 2],
    /// Forward evidence qualifying service and conditional command effects.
    #[serde(deserialize_with = "required_execution_qualification")]
    pub qualification: Option<ExecutionQualification>,
    pub evidence: ExecutionEvidence,
}

fn required_execution_qualification<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<ExecutionQualification>, D::Error> {
    Option::deserialize(deserializer)
}

impl ExecutionLaw {
    pub fn command_effect(
        &self,
        operation: CommandOperation,
        row: &super::kernel::StepRow,
    ) -> Result<&CommandEffectCell> {
        let proof = self.qualification.as_ref()
            .ok_or("Unknown: command effects lack prospective execution qualification")?;
        let mut matching = proof.command_effects.iter().filter(|cell| cell.matches(operation, row));
        let cell = matching.next().ok_or("Unknown: command effects lack coverage of this public event cell")?;
        if matching.next().is_some() {
            return Err("ambiguous conditional command effect coverage".into());
        }
        if cell.unresolved.upper > 0.0 {
            return Err("Unknown: successor support must retain an unresolved command obligation".into());
        }
        Ok(cell)
    }

    pub fn qualified_at(&self, now_ns: u64) -> bool {
        self.qualification.as_ref().is_some_and(|proof| {
            (proof.qualified_at_ns..proof.valid_until_ns).contains(&now_ns)
        })
    }

    pub fn validate(&self) -> Result<()> {
        self.service_fraction.validate()?;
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
        if let Some(proof) = &self.qualification {
            proof.scored_through.validate()?;
            for cell in &proof.command_effects {
                cell.validate()?;
            }
            if proof.qualified_at_ns >= proof.valid_until_ns
                || proof.scored_through.sequence == 0
                || proof.scored_through.sequence > self.evidence.through.sequence
                || (proof.scored_through.sequence == self.evidence.through.sequence
                    && proof.scored_through != self.evidence.through)
                || self.service_fraction == Interval::new(0.0, 1.0)?
                || proof.command_effects.is_empty()
            {
                return Err("invalid execution qualification".into());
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
        if self.expires_ns <= self.market.time_origin_ns {
            return Err("model authorization end precedes its clock origin".into());
        }
        if self.execution.qualification.as_ref().is_some_and(|proof| {
            proof.qualified_at_ns < self.market.time_origin_ns
                || proof.valid_until_ns > self.expires_ns
                || proof.scored_through.sequence > self.built_through.sequence
        }) {
            return Err("execution qualification is outside model scope".into());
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
