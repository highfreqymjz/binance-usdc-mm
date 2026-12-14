//! The released model: the public market law, the own-execution law and the
//! market support they were calibrated on. A model is data the Learner
//! publishes and the Trader installs; it authorizes no send by itself.
use super::interval::Interval;
use crate::Result;
use crate::joint::hawkes::{EventKind, Memory, Parameters};
use serde::{Deserialize, Serialize};
mod service;
pub use service::{ConditionalServiceLaw, PUBLIC_FIFO_ALLOCATION, PublicServiceCell, PublicServiceLaw, ServiceCondition, ServiceRow, truncated_service_mean};
pub(crate) use service::service_distribution;

/// Format of [`Model`].
pub const MODEL_SCHEMA_VERSION: u32 = 63;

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

/// The baseline covariates of the queue-reactive Hawkes law besides the
/// intercept: the depth imbalance of the traded contract's own book (final
/// design §2: only its own public streams). The one count the learning
/// window, the fit and the Official-Mark coordinates are built from.
pub const MARKET_COVARIATES: usize = 1;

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

impl MarketFeature {
    /// The market law's features in the order `Channel::weights` multiply
    /// them: the intercept, then the `MARKET_COVARIATES` covariates. The one
    /// list the Learner publishes and test fixtures are built from, so its
    /// length is `MARKET_COVARIATES + 1` by construction.
    pub fn law(imbalance_levels: usize) -> [MarketFeature; MARKET_COVARIATES + 1] {
        [MarketFeature::Intercept, MarketFeature::DepthImbalance { levels: imbalance_levels }]
    }

    /// Test support: the law's feature values at a balanced book (the
    /// intercept 1, every covariate 0), as long as `law` by construction.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn test_values() -> Vec<f64> {
        let mut values = vec![0.0; MARKET_COVARIATES + 1];
        values[0] = 1.0;
        values
    }

    /// Test support: zero baseline weights, one per feature of `law`.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn test_weights() -> Vec<f64> {
        vec![0.0; MARKET_COVARIATES + 1]
    }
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

/// How the memory of prehistory omitted before a formation cut starts. Its
/// realization is random and unobserved: only its expectation enters, as an
/// initial condition (`MarketState::omitted_prehistory_from_ns`), never as a
/// deterministic bound on the realized memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrehistoryInitialization {
    /// The stationary conditional mean of the subcritical law at the
    /// covariates first observed after the cut
    /// (`Parameters::stationary_mean_memory`), decayed from the cut.
    StationaryConditionalMean,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrehistoryCut {
    pub evidence_sha256: String,
    /// Parameter identity whose stationary conditional mean initializes the
    /// omitted prehistory. A reused cut keeps its original parameters.
    pub assumption_parameters_sha256: String,
    pub through: Watermark,
    pub formed_from_ns: u64,
    pub formed_through_ns: u64,
    pub method: PrehistoryInitialization,
}
impl PrehistoryCut {
    pub fn validate(&self) -> Result<()> {
        self.through.validate()?;
        if !is_sha256(&self.evidence_sha256)
            || !is_sha256(&self.assumption_parameters_sha256)
            || self.formed_from_ns > self.formed_through_ns
        {
            return Err("invalid market prehistory cut evidence".into());
        }
        let expected = crate::joint::controller::fingerprint(&(
            "market-prehistory-cut-v5",
            self.method,
            &self.assumption_parameters_sha256,
            &self.through,
            self.formed_from_ns,
            self.formed_through_ns,
        ))?;
        if expected != self.evidence_sha256 {
            return Err("market prehistory cut digest mismatch".into());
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
    /// Conditional stay-time exposure observed under these exact parameters.
    /// the generator builds rows only from these points and flux reached from them.
    pub conditional_exposure: ConditionalExposureEvidence,
    pub features: Vec<MarketFeature>,
    pub trained_through: Watermark,
    pub qualification: Option<MarketQualification>,
    pub memory_initialization: Option<MarketMemoryInitialization>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prehistory_cut: Option<PrehistoryCut>,
}

/// One observed market condition and the covered seconds spent there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionExposurePoint {
    /// Hawkes memory coordinates, channel × decay basis, in 1/s.
    pub memory: Vec<Vec<f64>>,
    /// Baseline covariates in `MarketLaw::features` order.
    pub features: Vec<f64>,
    pub seconds: f64,
    /// Events of each channel that ended this stay (the event counts N of
    /// the condition calibration, §4). Empty: not recorded (evidence from
    /// before counting); a chain with such a point keeps the public law.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<u64>,
}

/// Covered condition exposure for one frozen QR-Hawkes parameter set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionalExposureEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition: Option<super::condition::ConditionPartition>,
    pub parameters_sha256: String,
    pub through: Watermark,
    pub covered_seconds: f64,
    /// False when the learner's resource budget truncated this exposure.
    /// the generator must leave the affected conditional law unavailable.
    pub complete: bool,
    /// Shared by model snapshots and their segmented condition chains.
    pub points: std::sync::Arc<Vec<ConditionExposurePoint>>,
}

impl ConditionalExposureEvidence {
    fn same_support(&self, other: &Self) -> bool {
        self.parameters_sha256 == other.parameters_sha256
            && self.partition == other.partition && self.complete == other.complete
            && self.covered_seconds == other.covered_seconds && self.points == other.points
    }

    /// The same observed stays under another parameter identity on the same
    /// memory basis. The partition is fitted per parameters, so it is left
    /// for that fit (`fit_partition`).
    pub fn reidentified(mut self, parameters_sha256: &str) -> Self {
        self.parameters_sha256 = parameters_sha256.into();
        self.partition = None;
        self
    }
    pub fn empty(parameters_sha256: String, through: Watermark) -> Self {
        Self { partition: None, parameters_sha256, through, covered_seconds: 0.0, complete: true, points: Default::default() }
    }

    /// On model publication only, compare each channel's low/high rate
    /// regimes at its exposure-weighted mean. The Poisson likelihood gain
    /// must pay for the extra fitted rate and the choice of channel.
    pub fn fit_partition(&mut self, law: &Parameters) -> Result<()> {
        use super::condition::{ConditionPartition, intensities};
        let n = law.channels.len();
        let mut partition = ConditionPartition::coarse(n);
        if self.complete && self.points.len() > 1 && n > 0
            && self.points.iter().all(|p| p.events.len() == n)
        {
            let mut mean = vec![0.0; n];
            for p in self.points.iter() {
                let rates = intensities(law, &p.memory, &p.features)?;
                for (m, r) in mean.iter_mut().zip(rates) {
                    *m += r * (p.seconds / self.covered_seconds);
                }
            }
            let mut bins = vec![[(0.0_f64, 0.0_f64); 2]; n];
            for p in self.points.iter() {
                // The starting rate proposes a split. Its likelihood uses
                // actual dwell times and the leaf at the event's left limit,
                // just like ConditionLeaves::segment in the consumer.
                for (axis, base) in law.baseline(&p.features)?.into_iter().enumerate() {
                    let high = super::condition::high_seconds(law, p, axis, base, mean[axis])?;
                    bins[axis][0].0 += p.seconds - high;
                    bins[axis][1].0 += high;
                    bins[axis][usize::from(high == p.seconds)].1 += p.events[axis] as f64;
                }
            }
            let log_fit = |t: f64, k: f64| if k == 0.0 { 0.0 } else { k * (k / t).ln() };
            let mut best = (self.points.len() as f64).ln() + 2.0 * (n as f64).ln();
            let mut split = None;
            for (axis, [(t, k), (u, j)]) in bins.into_iter().enumerate() {
                if t <= 0.0 || u <= 0.0 { continue; }
                let gain = 2.0 * (log_fit(t, k) + log_fit(u, j) - log_fit(t + u, k + j));
                if gain.is_finite() && gain > best {
                    best = gain;
                    split = Some(axis);
                }
            }
            if let Some(axis) = split {
                let mut high = partition.boxes[0].clone();
                high.lower[axis] = Some(mean[axis]);
                partition.boxes[0].upper[axis] = Some(mean[axis]);
                partition.boxes.push(high);
            }
        }
        partition.validate(n)?;
        self.partition = Some(partition);
        Ok(())
    }

    fn validate(&self, law: &MarketLaw) -> Result<()> {
        if let Some(partition) = &self.partition {
            partition.validate(law.parameters.channels.len())?;
        }
        self.through.validate()?;
        if self.parameters_sha256 != law.parameters_sha256
            || !is_sha256(&self.parameters_sha256)
            || !self.covered_seconds.is_finite()
            || self.covered_seconds < 0.0
        {
            return Err("conditional exposure identity or watermark differs from its market law".into());
        }
        let mut total = 0.0;
        for point in self.points.iter() {
            if point.memory.len() != law.parameters.channels.len()
                || point.memory.iter().any(|channel| channel.len() != law.parameters.beta.len()
                    || channel.iter().any(|value| !value.is_finite() || *value < 0.0))
                || point.features.len() != law.features.len()
                || point.features.iter().any(|value| !value.is_finite())
                || !(point.seconds.is_finite() && point.seconds > 0.0)
                || !(point.events.is_empty() || point.events.len() == law.parameters.channels.len())
            {
                return Err("invalid conditional market exposure point".into());
            }
            law.parameters.baseline(&point.features)?;
            total += point.seconds;
        }
        if !total.is_finite()
            || (total - self.covered_seconds).abs() > 64.0 * f64::EPSILON * total.max(1.0)
            || (self.points.is_empty() != (self.covered_seconds == 0.0))
        {
            return Err("conditional exposure total differs from its retained points".into());
        }
        Ok(())
    }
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
        if !market.trained_through.covers(&self.trained_through) {
            return Ok(false);
        }
        Ok(market.trained_through.sequence > self.trained_through.sequence
            || market.trained_law_sha256()? == self.trained_law_sha256)
    }

    pub(crate) fn changes_basis(&self, market: &MarketLaw) -> Result<bool> {
        Ok(market.basis_sha256()? != self.basis_sha256)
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
        self.conditional_exposure.validate(self)?;
        if let Some(initialization) = &self.memory_initialization {
            initialization.validate(
                &self.parameters,
                &self.parameters_sha256,
                self.time_origin_ns,
            )?;
        }
        if let Some(cut) = &self.prehistory_cut {
            cut.validate()?;
        }
        if self.parameters.channels[0].weights.len() != self.features.len()
            || self.features.len() != MARKET_COVARIATES + 1
        {
            return Err("market law weights do not match its covariates".into());
        }
        if self.channel_for_aggressor(1).is_err() || self.channel_for_aggressor(-1).is_err() {
            return Err("market law lacks an aggressor channel".into());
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

    /// Whether the market memory formed at `formed_ns` has its prehistory
    /// cut evidence and `now_ns` is a valid cut after it: the omitted
    /// prehistory then starts at its stationary conditional mean
    /// (`PrehistoryInitialization`).
    pub fn prehistory_cut_at(&self, formed_ns: Option<u64>, now_ns: u64) -> Result<()> {
        let formed_ns = formed_ns.ok_or("market memory formation cut is unknown")?;
        self.prehistory_cut.as_ref()
            .filter(|cut| (cut.formed_from_ns..=cut.formed_through_ns).contains(&formed_ns))
            .ok_or("market memory has no prehistory cut at its formation cut")?;
        if now_ns < formed_ns {
            return Err("decision precedes market memory formation".into());
        }
        self.model_time(now_ns)?;
        self.model_time(formed_ns)?;
        Ok(())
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

    /// f = min(lots, D): P(D = 0) = 0.2, P(D = 1) = 0.3, P(D ≥ 2) = 0.5;
    /// a 2-lot sweep fills 0, 1 or 2 lots with the cost given f.
    #[test]
    fn disposal_sweep_fills_the_displayed_depth() {
        let law = DisposalDepthLaw {
            tick_atoms: 1, lot_atoms: 1, forgetting_per_second: 0.0,
            sides: [Some(DisposalDepthSide {
                probability: vec![0.2, 0.3, 0.5],
                cost_support: SweepCostSupport {
                    covered: vec![None, Some(Interval::point(1.0)), Some(Interval::point(3.0))],
                    partial: vec![None, Some(Interval::point(1.0)), None],
                    maximum_request_lots: 2,
                },
            }), None],
        };
        law.validate().unwrap();
        let outcomes = law.sweep(0, 2).unwrap();
        assert_eq!(outcomes.iter().map(|o| o.filled_lots).collect::<Vec<_>>(), vec![0, 1, 2]);
        assert_eq!(outcomes.iter().map(|o| o.probability).collect::<Vec<_>>(), vec![0.2, 0.3, 0.5]);
        assert_eq!((outcomes[1].cost_ticks, outcomes[2].cost_ticks), (Interval::point(1.0), Interval::point(3.0)));
        let one = law.sweep(0, 1).unwrap();
        assert_eq!((one[1].filled_lots, one[1].probability, one[1].cost_ticks), (1, 0.8, Interval::point(1.0)));
        assert!(law.sweep(0, 3).unwrap_err().to_string().starts_with("Unknown"));
        assert!(law.sweep(1, 1).unwrap_err().to_string().starts_with("Unknown"));
    }

    #[test]
    fn prehistory_cut_is_formation_cut_scoped() -> Result<()> {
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
                        weights: MarketFeature::test_weights(),
                        mark_scale: 1.0,
                        marks: MarkLaw {
                            bins: vec![MarkBin { lower: 1, upper: 1, offset: 0, probability: 1.0 }],
                            tail_start: 2,
                            tail_probability: 0.0,
                            tail_success: 0.5,
                            tail_offset: 0, fit_events: 2.0, fit_tail_events: 1.0,
                        },
                    })
                    .to_vec(),
            },
            parameters_sha256: parameters_sha256.clone(),
            conditional_exposure: ConditionalExposureEvidence::empty(
                parameters_sha256.clone(),
                Watermark { sequence: 1, chain_sha256: "2".repeat(64) },
            ),
            features: MarketFeature::law(1).to_vec(),
            trained_through: Watermark { sequence: 1, chain_sha256: "2".repeat(64) },
            qualification: None,
            memory_initialization: None,
            prehistory_cut: None,
        };
        law.validate()?;
        let late = formed + 60_000_000_000;
        assert!(law.prehistory_cut_at(Some(formed), late).is_err());

        let mut proof = PrehistoryCut {
            evidence_sha256: "4".repeat(64),
            assumption_parameters_sha256: parameters_sha256.clone(),
            through: Watermark { sequence: 1, chain_sha256: "2".repeat(64) },
            formed_from_ns: formed,
            formed_through_ns: formed,
            method: PrehistoryInitialization::StationaryConditionalMean,
        };
        proof.evidence_sha256 = crate::joint::controller::fingerprint(&(
            "market-prehistory-cut-v5",
            proof.method,
            &proof.assumption_parameters_sha256,
            &proof.through,
            proof.formed_from_ns,
            proof.formed_through_ns,
        ))?;
        law.prehistory_cut = Some(proof);
        law.validate()?;
        assert!(law.prehistory_cut_at(Some(formed + 1), late).is_err());
        law.prehistory_cut_at(Some(formed), formed)?;

        Ok(())
    }
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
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
    /// Posts refused for a reason other than crossing (a crossing refusal
    /// is the applied branch meeting a moved book).
    pub rejections: u64,
    /// Resting exposure of own Maker orders, seconds.
    pub exposure_seconds: f64,
    /// Best-quote changes of the canonical book not explained by an
    /// aggregate trade, per side, and the covered seconds they were counted on.
    pub touch_shifts: [u64; 2],
    pub touch_shift_up: [u64; 2],
    /// The joint law of a touch shift's marks over the same exposure: per
    /// (best bid change, best ask change) in price atoms, the shift frames
    /// with it, sorted; a frame changes at least one side.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub touch_shift_marks: Vec<([i64; 2], u64)>,
    /// Shift frames whose changes were not retained (earlier evidence).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub touch_shift_unresolved: u64,
    pub touch_exposure_seconds: f64,
    pub tracked_orders: u64,
    pub through: Watermark,
}

impl ExecutionEvidence {
    /// Mean lifetime of closed resting tracks only. Unmatched fill packets
    /// and the current open cohort have no matching duration here.
    pub(crate) fn closed_residence(&self) -> Option<f64> {
        (self.tracked_orders > 0).then(|| self.exposure_seconds / self.tracked_orders as f64)
    }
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
/// the forward law (a lot of a ahead in a level of L leaves at
/// ωκL/(ωa + L − a)) and the parameter the labels estimate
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
    /// External lots added at the best bid and ask net of removals inside
    /// one depth window (a lower estimate), and the seconds each best level
    /// was followed: the addition rate of the visible level, lots/s.
    pub added_lots: [f64; 2],
    pub level_seconds: [f64; 2],
    /// The displayed levels behind the best, by distance: entry d − 1 is
    /// the level d ticks behind the best bid (0) and ask (1), with the
    /// same external removals, lot-seconds, net additions and followed
    /// seconds as the best level's (`DepthLevelEvidence`). As deep as the
    /// covered book was observed; a distance never followed is Unknown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depth: Vec<DepthLevelEvidence>,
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

/// The evolution of one displayed level behind the best (final design §3
/// FIFO, the queue an order behind the touch waits in): over windows
/// between two timed depth updates in which the level stayed at this
/// distance behind the best, the best never reached it and no print was at
/// its price, the external lots that left (a net fall: a lower estimate,
/// as at the best) and the external lot-seconds displayed, and the
/// external lots added (a net rise) over the seconds followed. Own lots
/// are in neither.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepthLevelEvidence {
    pub removed_lots: [f64; 2],
    pub lot_seconds: [f64; 2],
    pub added_lots: [f64; 2],
    pub level_seconds: [f64; 2],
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
    pub reached: u64,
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
    /// observed. An empty calibration has no schedule identity.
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

/// The private conditional price response of own fills (final design §3
/// price, §6.3): θ per side (0 own bids, 1 own asks), 1/(lot·tick), of the
/// support-preserving exponential tilt the event law applies to each
/// event's joint mark law, p_θ(m) ∝ p(m)·exp(θ_b f_b ΔM + θ_a f_a ΔM) with
/// f_s the own lots the mark fills on side s and ΔM its mid change in
/// ticks (`control::forecast::tilt_fill_marks`). The event's rate is not
/// changed and no separate return term exists: the tilted marks carry the
/// price change, so nothing is added to the public drift. Fitted at the
/// window level against matured private labels and their frozen exposure
/// response; zero (the public law) unless that fit is identified.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillPriceResidualLaw {
    pub tilt: [f64; 2],
    /// Matured window labels of each side behind the fit.
    pub labels: [u64; 2],
    /// The hierarchical fit is identified (module `price_tilt` of the
    /// Learner); without it `tilt` is zero.
    pub identified: bool,
}

impl FillPriceResidualLaw {
    pub const ZERO: Self = Self { tilt: [0.0; 2], labels: [0; 2], identified: false };

    fn no_observations() -> Self {
        Self::ZERO
    }

    fn is_zero(&self) -> bool {
        *self == Self::ZERO
    }

    pub fn validate(&self) -> Result<()> {
        if self.tilt.iter().any(|value| !value.is_finite()) {
            return Err("fill price tilt is not finite".into());
        }
        if !self.identified && self.tilt != [0.0; 2] {
            return Err("fill price tilt exists without an identified fit".into());
        }
        if self.identified && self.labels.contains(&0) {
            return Err("fill price tilt is identified without labels of both sides".into());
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
    /// The level `distance` ticks behind the best on `side` (0 bid, 1
    /// ask): its removal rate per displayed external lot and its addition
    /// rate, 1/s. Unknown for a distance never followed: no removal law
    /// without displayed lot-seconds, no addition law without seconds.
    pub fn depth_rates(&self, side: usize, distance: u64) -> Result<(f64, f64)> {
        let index = usize::try_from(distance).ok().and_then(|distance| distance.checked_sub(1))
            .ok_or("a depth level is behind the best")?;
        let evidence = self.evidence.depth.get(index)
            .ok_or("Unknown: no displayed level was followed this far behind the best")?;
        let (lot_seconds, seconds) = (evidence.lot_seconds[side], evidence.level_seconds[side]);
        if !(lot_seconds > 0.0 && seconds > 0.0) {
            return Err("Unknown: the displayed level this far behind the best lacks exposure".into());
        }
        Ok((evidence.removed_lots[side] / lot_seconds, evidence.added_lots[side] / seconds))
    }

    /// The mean α_d/κ_d of the invariant law Poisson(α_d/κ_d) of the level
    /// `distance` ticks behind the best on `side`, under its depth law at
    /// that frozen distance (`depth_rates`: lots join at α_d, each leaves at
    /// κ_d, an immigration–death chain); 0 without additions. Unknown where
    /// the distance has no depth law, its lots join and never leave (no
    /// invariant law), or the mean is beyond the exact lot range of f64.
    /// The one criterion of the model's deep levels: the release's
    /// reaction domain (`reference::Domain::depth_in_model`), the level an
    /// unfollowed order joins (`market_events::untracked_level`) and the
    /// Learner's check of it against the covered book.
    pub fn invariant_level_mean(&self, side: usize, distance: u64) -> Result<f64> {
        let (removal, addition) = self.depth_rates(side, distance)?;
        if !(removal.is_finite() && removal >= 0.0 && addition.is_finite() && addition >= 0.0) {
            return Err("depth level rates are not rates".into());
        }
        if addition == 0.0 {
            return Ok(0.0);
        }
        if removal == 0.0 {
            return Err("Unknown: lots join the level this far behind the best and none leaves: no invariant law".into());
        }
        let mean = addition / removal;
        if !(mean.is_finite() && mean < (1u64 << 52) as f64) {
            return Err("Unknown: the invariant depth level law is beyond the lot range".into());
        }
        Ok(mean)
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
                .chain(&evidence.added_lots).chain(&evidence.level_seconds)
                .chain([&evidence.odds_information])
                .any(|value| !(value.is_finite() && *value >= 0.0))
            || !evidence.odds_score.is_finite()
            || evidence.lot_seconds.iter().any(|exposure| *exposure <= 0.0)
            || evidence.level_seconds.iter().any(|exposure| *exposure <= 0.0)
            || evidence.depth.iter().any(|level| level.removed_lots.iter().chain(&level.lot_seconds)
                .chain(&level.added_lots).chain(&level.level_seconds)
                .any(|value| !(value.is_finite() && *value >= 0.0)))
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
    pub service: ConditionalServiceLaw,
    /// How the queue ahead of an own order leaves without a trade. None
    /// (Unknown) until the public depth has covered exposure.
    #[serde(deserialize_with = "Option::deserialize")]
    pub queue_removal: Option<QueueRemovalLaw>,
    /// The private tilt of the fill-conditional price response; zero
    /// unless identified: the public conditional response alone (the base
    /// law).
    #[serde(default = "FillPriceResidualLaw::no_observations", skip_serializing_if = "FillPriceResidualLaw::is_zero")]
    pub price_residual: FillPriceResidualLaw,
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
    /// The displayed depth an authorized reduction sweeps (final design
    /// §5.2 terminal disposal). None (Unknown) before the Learner tracked it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposal_depth: Option<DisposalDepthLaw>,
    /// The external lots at a new best level (final design §3–§4). None
    /// (Unknown) before the Learner observed any market move of the best.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touch_depth: Option<TouchDepthLaw>,
    /// The delay of an own fill's private report after the public print
    /// that filled it. None (Unknown) before any own fill was paired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_delay: Option<ReportDelayLaw>,
    pub evidence: ExecutionEvidence,
}

/// The private report clock of own fills (final design §3, late reports),
/// measured on the Core clock from the committed public print that holds
/// the own trade to the committed private fill: the share of reports at or
/// before their print (`immediate`) and, for the others, an exponential
/// clock of the same mean delay (`delayed_seconds` over the delayed
/// reports; the declared clock approximation, as for the Mark clock).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportDelayLaw {
    pub reports: u64,
    pub immediate: u64,
    pub delayed_seconds: f64,
}

impl ReportDelayLaw {
    pub fn validate(&self) -> Result<()> {
        if self.reports == 0 || self.immediate > self.reports
            || !(self.delayed_seconds.is_finite() && self.delayed_seconds >= 0.0)
            || ((self.immediate < self.reports) != (self.delayed_seconds > 0.0))
        {
            return Err("invalid fill report delay law".into());
        }
        Ok(())
    }

    pub fn immediate_share(&self) -> f64 {
        self.immediate as f64 / self.reports as f64
    }

    /// Reports per second of a delayed report; None when every report
    /// came with its print.
    pub fn rate(&self) -> Option<f64> {
        (self.immediate < self.reports).then(|| (self.reports - self.immediate) as f64 / self.delayed_seconds)
    }
}

/// The public law of the external whole lots displayed at the best level
/// right after a market move of the best (own-caused moves excluded), per
/// side (0 bid, 1 ask) and direction (0 improved, 1 worsened): atoms
/// (lots, probability) with their observation counts. Its additions and
/// removals between moves are `QueueRemovalEvidence::added_lots /
/// level_seconds` and `QueueRemovalLaw::per_lot_second`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TouchDepthLaw {
    pub lot_atoms: i64,
    pub after_shift: [[Vec<(u64, f64)>; 2]; 2],
    pub observations: [[u64; 2]; 2],
}

impl TouchDepthLaw {
    pub fn validate(&self) -> Result<()> {
        if self.lot_atoms <= 0 {
            return Err("invalid touch depth basis".into());
        }
        for (laws, counts) in self.after_shift.iter().zip(&self.observations) {
            for (law, &count) in laws.iter().zip(counts) {
                let total: f64 = law.iter().map(|(_, probability)| probability).sum();
                if (count == 0) != law.is_empty()
                    || law.windows(2).any(|pair| pair[0].0 >= pair[1].0)
                    || law.iter().any(|(_, probability)| !(probability.is_finite() && *probability > 0.0))
                    || (!law.is_empty() && (total - 1.0).abs() > 1e-9)
                {
                    return Err("invalid touch depth law".into());
                }
            }
        }
        Ok(())
    }

    /// The new level's lots on `side` after a move of its best, conditioned
    /// on at least `minimum` lots (an own order already at the new best
    /// shows that many external lots ahead of it). Unknown without mass.
    pub fn after(&self, side: usize, improved: bool, minimum: u64) -> Result<Vec<(u64, f64)>> {
        let law = self.after_shift.get(side).ok_or("invalid touch depth side")?[usize::from(!improved)]
            .iter().filter(|(lots, _)| *lots >= minimum).copied().collect::<Vec<_>>();
        let total: f64 = law.iter().map(|(_, probability)| probability).sum();
        if !(total > 0.0) {
            return Err("Unknown: no observed new best level of this kind".into());
        }
        Ok(law.into_iter().map(|(lots, probability)| (lots, probability / total)).collect())
    }
}

/// The public law of the external displayed depth a reduce-only sweep takes
/// (final design §5.2, the authorized disposal's executions): per reducing
/// side (0 sells into the bids, 1 buys from the asks), over d = 0..=K whole
/// lots (the last cell D ≥ K), with time-weighted fill probabilities and
/// measured conditional sweep-cost enclosures. A side without evidence is
/// unavailable; cost bounds are conditional on the model's observed support.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisposalDepthLaw {
    pub tick_atoms: i64,
    pub lot_atoms: i64,
    pub sides: [Option<DisposalDepthSide>; 2],
    /// κ, 1/s, learned from the prospective error.
    pub forgetting_per_second: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisposalDepthSide {
    pub probability: Vec<f64>,
    /// Enclosures of the measured sweep cost given the fill outcomes.
    pub cost_support: SweepCostSupport,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepCostSupport {
    /// Costs for requested m when D >= m, by m.
    pub covered: Vec<Option<Interval>>,
    /// Costs for filled d when D = d, by d.
    pub partial: Vec<Option<Interval>>,
    /// Earlier observations censored at a smaller K leave support
    /// unresolved for any request strictly above this threshold.
    pub maximum_request_lots: usize,
}

/// The outcome law of one reduce-only sweep of `lots`: P(filled = f) and
/// a cost enclosure (ticks from the mid, summed over filled lots) given f.
#[derive(Debug, Clone, PartialEq)]
pub struct SweepOutcome {
    pub filled_lots: u64,
    pub probability: f64,
    pub cost_ticks: Interval,
}

impl DisposalDepthLaw {
    pub fn validate(&self) -> Result<()> {
        if self.tick_atoms <= 0 || self.lot_atoms <= 0
            || !(self.forgetting_per_second.is_finite() && self.forgetting_per_second >= 0.0)
        {
            return Err("invalid disposal depth law basis".into());
        }
        for side in self.sides.iter().flatten() {
            let cells = side.probability.len();
            let total: f64 = side.probability.iter().sum();
            let support = &side.cost_support;
            if support.covered.len() != cells || support.partial.len() != cells
                || support.maximum_request_lots >= cells
                || support.covered.iter().chain(&support.partial).flatten()
                    .any(|cost| cost.validate().is_err() || cost.lower < 0.0)
            {
                return Err("invalid disposal cost support".into());
            }
            if cells == 0 || side.probability.iter().any(|value| !(value.is_finite() && *value >= 0.0))
                || (total - 1.0).abs() > 1e-9
            {
                return Err("invalid disposal depth side".into());
            }
        }
        Ok(())
    }

    /// The sweep of `lots` on `side`: f = min(lots, D). Lots beyond the
    /// tracked K are Unknown (the law says only D ≥ K there).
    pub fn sweep(&self, side: usize, lots: u64) -> Result<Vec<SweepOutcome>> {
        let law = self.sides.get(side).ok_or("invalid sweep side")?.as_ref()
            .ok_or("Unknown: no disposal depth law on the reducing side")?;
        let lots_index = usize::try_from(lots).map_err(|_| "sweep size overflow")?;
        let support = &law.cost_support;
        if lots_index > support.maximum_request_lots {
            return Err("Unknown: sweep exceeds measured cost support".into());
        }
        let cost = |cells: &[Option<Interval>], count: usize| -> Result<Interval> {
            if count == 0 {
                Ok(Interval::point(0.0))
            } else {
                cells.get(count).copied().flatten().ok_or_else(|| {
                    "Unknown: sweep lacks a cost enclosure for its fill outcome".into()
                })
            }
        };
        let mut outcomes = Vec::with_capacity(lots_index + 1);
        for d in 0..lots_index {
            let probability = law.probability[d];
            if probability > 0.0 {
                outcomes.push(SweepOutcome { filled_lots: d as u64, probability, cost_ticks: cost(&support.partial, d)? });
            }
        }
        let full: f64 = law.probability[lots_index..].iter().sum();
        if full > 0.0 {
            outcomes.push(SweepOutcome { filled_lots: lots, probability: full, cost_ticks: cost(&support.covered, lots_index)? });
        }
        Ok(outcomes)
    }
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
    /// most c·(`seconds` − c) (a law on [0, `seconds`] of mean c); merged
    /// groups' by the law of total variance.
    pub variance: f64,
}

impl ConfirmationLatencyPoint {
    /// A point whose added mass is one atom at its own time.
    pub fn at(seconds: f64, point: f64) -> Self {
        Self { seconds, point, mean_seconds: seconds, variance: 0.0 }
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
    /// A post-only Post of a healthy channel with its request admitted,
    /// before its first residual refusal: the structural hypothesis that the
    /// venue refuses it only by crossing (-5022), with residual share zero.
    /// Crossing is not part of this share: the generator resolves it at the
    /// order's arrival against the economic BBO (`market_events`), so a
    /// crossing refusal is the applied branch meeting a moved book. Every
    /// other refusal code is excluded before Send by this system's own
    /// checks (contract filters and price band, the request budget's
    /// admission, the funded margin lattice, at most one own order a side)
    /// or is a defect of the request; the first residual refusal observed
    /// ends the hypothesis and the share is then estimated from the answers.
    StructuralNoPostRefusal,
}

/// The time from a decision cut to a command's settlement, for Post,
/// Cancel and Amend, by outcome (final design §6, §12): applied
/// (`operations`), terminated instead of amended (`amend_terminated`) and
/// rejected (`rejected`), each a cumulative incidence F_c(t) = p_c·R(t), R the
/// resolution clock (`answered`) and p_c the outcome's share.
///
/// A command is settled by the venue's answer within the request timeout
/// or, past it, by a query of the order by its identity (final design §3
/// 命令, final design "Binance 连接"), so R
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
/// every atom of the full samples' law. The conditional receipt kernel
/// reads the step law at its time bounds. Error relative to the full
/// samples' law is published in two parts:
/// - `thinning`: what the thinning skipped, a numerical error of the
///   published step law: the largest rise skipped between two retained
///   points. Every law here is thinned once (the resolution clock R and
///   the laws scaled from it), so it is zero at the law's own retained
///   points: there the published value is the thinned law's.
/// - `resolution`: the sample sketches' gaps (the local delays, the
///   channel's round trips and the own answers, each at its weight) and
///   the query rounds not unrolled. It is the resolution of the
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
    /// Post, Cancel, Amend: the phase breakpoints the production law reads
    /// (`kernel::phases::PhaseLaw::of`); None is every retained point of
    /// `answered`. The law's own nested breakpoints (`phase_family`) at the
    /// phase count chosen by prospective evidence and resource
    /// (`phase_score_differences`), never a fixed count (final design §2).
    pub phase_breakpoints: [Option<Vec<f64>>; 3],
    /// Post, Cancel, Amend: the evidence of that choice, None before a
    /// selection scored any sample.
    pub phase_selection: [Option<PhaseSelection>; 3],
    /// The command clock (ns) of the latest matured command the law was
    /// formed from: commands matured after it are prospective for this law.
    pub formed_through_ns: u64,
}

/// The accumulated log score gain of one candidate count (phases, mark
/// bins) over the count in force, across formations, until the count in
/// force changes. Each sample's difference d enters with the weight
/// w = exp(−η·age) at the forgetting rate η its block has learned (final
/// design §6.3), so an old sample counts less than a recent one: the
/// samples taken, W = Σ w, W₂ = Σ w², S = Σ w d and Q = Σ w d², discounted
/// to `at_ns`. With η = 0 every weight is one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoreGain {
    pub samples: u64,
    pub weight: f64,
    pub weight_squared: f64,
    pub sum: f64,
    pub squares: f64,
    pub at_ns: u64,
}

impl ScoreGain {
    /// One sample's difference at `at_ns`, at forgetting rate `per_second`.
    pub fn add(&mut self, at_ns: u64, difference: f64, per_second: f64) {
        let rate = if per_second.is_finite() && per_second > 0.0 { per_second } else { 0.0 };
        let weight = if at_ns >= self.at_ns {
            let rho = (-rate * (at_ns - self.at_ns) as f64 / 1e9).exp();
            self.weight *= rho;
            self.weight_squared *= rho * rho;
            self.sum *= rho;
            self.squares *= rho;
            self.at_ns = at_ns;
            1.0
        } else {
            (-rate * (self.at_ns - at_ns) as f64 / 1e9).exp()
        };
        self.samples = self.samples.saturating_add(1);
        self.weight += weight;
        self.weight_squared += weight * weight;
        self.sum += weight * difference;
        self.squares += weight * difference * difference;
    }

    /// The effective number of samples, W²/W₂.
    pub fn effective_samples(&self) -> f64 {
        if self.weight_squared > 0.0 { self.weight * self.weight / self.weight_squared } else { 0.0 }
    }

    /// The standard error of the weighted sum S: with the weighted variance
    /// v = Q/W − (S/W)² and n = W²/W₂, √(W₂ v n/(n − 1)) (for unit weights
    /// √(n/(n − 1) Σ (d − d̄)²)); None at most one effective sample.
    pub fn standard_error(&self) -> Option<f64> {
        let n = self.effective_samples();
        (n > 1.0 && self.weight > 0.0).then(|| {
            let mean = self.sum / self.weight;
            let variance = (self.squares / self.weight - mean * mean).max(0.0);
            (self.weight_squared * variance * n / (n - 1.0)).sqrt()
        })
    }

    /// Whether the gain is positive beyond its standard error.
    pub fn established(&self) -> bool {
        self.standard_error().is_some_and(|error| self.sum > 0.0 && self.sum > error)
    }
}

/// The evidence behind the phase count in force (the Learner's
/// accumulated `kernel::phases::ScoreGain`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhaseSelection {
    /// The breakpoint count in force.
    pub phases: usize,
    /// The prospective commands scored since it came in force (or, at its
    /// change, those that established it).
    pub samples: u64,
    /// The largest accumulated log score gain of another count over it,
    /// at least 0, and its standard error (0 below two samples); at a
    /// change, the gain that established the new count.
    pub gain: f64,
    pub standard_error: f64,
}

impl ConfirmationLatencyLaw {
    // Selection gains and sample clocks govern prospective scoring only.
    // Keep support, outcome sources, the selected phases and error bounds.
    fn same_prediction(&self, other: &Self) -> bool {
        self.operations == other.operations && self.answered == other.answered
            && self.amend_terminated == other.amend_terminated && self.rejected == other.rejected
            && self.thinning == other.thinning && self.resolution == other.resolution
            && self.answered_tail_seconds == other.answered_tail_seconds
            && self.phase_breakpoints == other.phase_breakpoints
            && self.basis.iter().zip(&other.basis).all(|(a, b)|
                a.source == b.source && a.hazard_ratio == b.hazard_ratio
                && a.outcome_share_known == b.outcome_share_known
                && a.rejection_share == b.rejection_share && a.termination_share == b.termination_share
                && a.rejection_source == b.rejection_source)
    }

    /// The production phase breakpoints of `operation` (None: every
    /// retained point).
    pub fn phase_breakpoints(&self, operation: CommandOperation) -> Option<&[f64]> {
        self.phase_breakpoints[Self::index(operation)].as_deref()
    }

    /// The breakpoints of `operation` for every phase count, nested and
    /// decided by the law's own formation data
    /// (`kernel::phases::PhaseLaw::nested_breakpoints`), shortest first.
    /// A failed merge can leave the smallest set larger than one.
    pub fn phase_family(
        &self, operation: CommandOperation, work: &mut dyn crate::control::inventory::SolverWork,
    ) -> Result<Vec<Vec<f64>>> {
        crate::control::kernel::phases::PhaseLaw::nested_breakpoints(self, operation, work)
    }

    /// The published breakpoints of `operation` at `phases` breakpoints (at
    /// most every retained point, which is None).
    pub fn breakpoints_at(
        &self, operation: CommandOperation, phases: usize, work: &mut dyn crate::control::inventory::SolverWork,
    ) -> Result<Option<Vec<f64>>> {
        let retained = self.answered[Self::index(operation)].len();
        if phases == 0 || phases >= retained {
            return Ok(None);
        }
        let points = crate::control::kernel::phases::PhaseLaw::merge_until(self, operation, phases, work, |_| {})?;
        if points.len() != phases {
            return Err("Unknown: no supported merge reaches the requested command phase count".into());
        }
        Ok(Some(points))
    }

    /// The breakpoint count this law publishes for `operation`.
    pub fn phase_count(&self, operation: CommandOperation) -> usize {
        self.phase_breakpoints(operation).map_or(self.answered[Self::index(operation)].len(), <[f64]>::len)
    }

    /// The log score differences of every phase count of `operation`'s
    /// nested family (`phase_family`) against the count this law publishes,
    /// sample by sample, on `samples` — (age in s of the observed answer,
    /// outcome 0 applied / 1 terminated / 2 rejected) or (age reached, None)
    /// for a censored command, matured after this law was formed — within
    /// `work` (`kernel::phases::PhaseLaw::score_differences`). Returns
    /// (count, differences).
    pub fn phase_score_differences(
        &self, operation: CommandOperation, samples: &[(f64, Option<usize>)],
        work: &mut dyn crate::control::inventory::SolverWork,
    ) -> Result<Vec<(usize, Vec<f64>)>> {
        let family = self.phase_family(operation, work)?;
        let incumbent = family.iter().position(|points| points.len() == self.phase_count(operation))
            .ok_or("Unknown: installed phase count is outside the supported family")?;
        let mut differences = crate::control::kernel::phases::PhaseLaw::score_differences(
            self, operation, &family, incumbent, samples, work,
        )?;
        for (index, _) in &mut differences {
            *index = family[*index].len();
        }
        Ok(differences)
    }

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

    fn laws(&self) -> impl Iterator<Item = &Vec<ConfirmationLatencyPoint>> {
        self.operations.iter().chain(&self.answered).chain(self.amend_terminated.as_ref())
            .chain(self.rejected.iter().flatten())
    }

    /// What the point law of `operation` rests on.
    pub fn basis(&self, operation: CommandOperation) -> &CommandLawBasis {
        &self.basis[Self::index(operation)]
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
        if self.thinning.iter().chain(&self.resolution)
            .any(|error| !(0.0..=1.0).contains(error))
        {
            return Err("confirmation latency discretization outside the unit interval".into());
        }
        if self.answered_tail_seconds.iter().flatten().any(|seconds| !(seconds.is_finite() && *seconds >= 0.0)) {
            return Err("command settlement tail is not a time".into());
        }
        if self.phase_selection.iter().flatten().any(|selection| !(selection.phases > 0
            && selection.gain.is_finite() && selection.gain >= 0.0
            && selection.standard_error.is_finite() && selection.standard_error >= 0.0))
        {
            return Err("phase selection evidence is not a count and a score gain".into());
        }
        for (breakpoints, points) in self.phase_breakpoints.iter().zip(&self.answered) {
            if let Some(times) = breakpoints
                && (times.windows(2).any(|pair| pair[0] >= pair[1])
                    || times.iter().any(|time| !points.iter().any(|point| point.seconds == *time))
                    || times.last() != points.last().map(|point| &point.seconds))
            {
                return Err("phase breakpoints must be increasing retained times ending at the last".into());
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
            && self.same_command_parameters(other)
            && self.evidence.touch_shifts == other.evidence.touch_shifts
            && self.evidence.touch_shift_up == other.evidence.touch_shift_up
            && self.evidence.touch_shift_marks == other.evidence.touch_shift_marks
            && self.evidence.touch_shift_unresolved == other.evidence.touch_shift_unresolved
            && self.evidence.touch_exposure_seconds == other.evidence.touch_exposure_seconds
    }

    /// The laws that change only with own orders: the command laws (their
    /// shares are in `ConfirmationLatencyLaw::basis`), fill-price residual,
    /// and booked-fee correction. The public queue removal law is not one of
    /// them: its rate and evidence move with every ticker. Its rate is
    /// compared in `same_execution_parameters`, and the learner keeps a model
    /// whose removal law moved only there with its private ahead odds equal.
    /// Comparing the whole law here rebuilt and switched the model at every
    /// cut (Tokyo 2026-12-13: 580 switches in 3 minutes, each differing only
    /// in `queue_removal` evidence and the build cut).
    pub fn same_command_parameters(&self, other: &Self) -> bool {
        // Compare the functions read by the kernel. Observation counts
        // stay on the frozen law for recovery checks (missing_from), and
        // advance independently in the learner's evidence checkpoint.
        let delay = |law: &ReportDelayLaw| (law.immediate_share(), law.rate());
        self.evidence.closed_residence() == other.evidence.closed_residence()
            && self.service.public == other.service.public
            && self.service.rows.len() == other.service.rows.len()
            && self.service.rows.iter().zip(&other.service.rows).all(|(a, b)|
                a.condition == b.condition && a.allocation_probability == b.allocation_probability)
            && self.disposal_depth == other.disposal_depth
            && match (&self.touch_depth, &other.touch_depth) {
                (Some(a), Some(b)) => a.lot_atoms == b.lot_atoms && a.after_shift == b.after_shift,
                (None, None) => true,
                _ => false,
            }
            && self.report_delay.as_ref().map(delay) == other.report_delay.as_ref().map(delay)
            && (self.fee_residual.observations == 0) == (other.fee_residual.observations == 0)
            && self.fee_residual.schedule == other.fee_residual.schedule
            && self.fee_residual.observed_mean_rate == other.fee_residual.observed_mean_rate
            && self.price_residual.identified == other.price_residual.identified
            && self.price_residual.tilt == other.price_residual.tilt
            && match (&self.confirmation_latency, &other.confirmation_latency) {
                (Some(a), Some(b)) => a.same_prediction(b),
                (None, None) => true,
                _ => false,
            }
    }

    pub fn validate(&self) -> Result<()> {
        self.service.validate()?;
        if let Some(removal) = &self.queue_removal {
            removal.validate()?;
        }
        if let Some(latency) = &self.confirmation_latency {
            latency.validate()?;
        }
        self.fee_residual.validate()?;
        self.price_residual.validate()?;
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
    pub minimum_mark_ticks: i64,
    pub maximum_mark_ticks: i64,
}
impl MarketSupport {
    /// The support the exchange's price rules allow: every Mark tick from
    /// the first positive tick at or above `min_price` to the tick floor of
    /// `max_price` (0: no maximum, the largest tick an i64 price holds).
    /// Derived, never configured (closeout contract §2.1).
    pub fn of_limits(limits: &crate::rules::LimitRules) -> Result<Self> {
        limits.validate()?;
        let tick = limits.units.tick;
        let first = (limits.min_price + tick - 1) / tick;
        let last = if limits.max_price == 0 { i64::MAX } else { limits.max_price } / tick;
        let support = Self { minimum_mark_ticks: first.max(1), maximum_mark_ticks: last };
        support.validate()?;
        Ok(support)
    }

    pub fn validate(&self) -> Result<()> {
        if self.minimum_mark_ticks <= 0
            || self.maximum_mark_ticks < self.minimum_mark_ticks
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
    /// Background evidence review time. Preserve the signed WAL field name.
    #[serde(rename = "expires_ns")]
    pub review_at_ns: u64,
    pub built_through: Watermark,
    /// The Core's admission of its FIFO filter expansions, measured when the
    /// model was published (`QueueFilterBudget`); None before a measurement:
    /// every expansion is then refused and queue laws are Unknown.
    #[serde(deserialize_with = "Option::deserialize")]
    pub queue_filter_budget: Option<QueueFilterBudget>,
}

/// The resources the Core may spend on the conditional FIFO expansions of
/// one event (`control::execution`, final design §7: budgets from measured
/// resources, checked before allocation, frozen with the published model so
/// a WAL replay expands the same way). The unit of both is one successor
/// entry of an expansion (`bytes_per_state` bytes):
/// * `states`: entries alive at once, floor(B / bytes_per_state()) for the
///   Core's measured memory share B;
/// * `work`: entries formed per event, the measured expansion throughput
///   (entries per CPU second) times the event's share of the decision
///   latency objective.
/// An expansion whose size, computed before it is formed, exceeds either
/// leaves that order's queue law Unknown; nothing is truncated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueFilterBudget {
    pub states: u64,
    pub work: u64,
}

impl QueueFilterBudget {
    /// Bytes of one successor entry: the largest entry any expansion forms
    /// (the window enumeration's (state, queue ahead, mass) and the entry
    /// bridge's (state, mass)).
    pub fn bytes_per_state() -> usize {
        std::mem::size_of::<((i64, i64, i64), i64, f64)>()
            .max(std::mem::size_of::<((i64, Option<i64>, i64, i64, i64), f64)>())
    }

    pub fn validate(&self) -> Result<()> {
        if self.states == 0 || self.work == 0 {
            return Err("queue filter budget without room".into());
        }
        Ok(())
    }
}
impl PartialEq for Model {
    fn eq(&self, other: &Self) -> bool {
        self.schema_version == other.schema_version
            && self.contract_sha256 == other.contract_sha256
            && self.market == other.market
            && self.execution == other.execution
            && self.support == other.support
            && self.review_at_ns == other.review_at_ns
            && self.built_through == other.built_through
            && self.queue_filter_budget == other.queue_filter_budget
    }
}
impl Model {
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
    /// support and contract. They may differ in their
    /// evidence cuts (built, trained, scored through), their market memory
    /// initialization and their execution evidence counts, none of which a
    /// decision on an installed memory reads.
    pub fn same_economic_law(&self, other: &Self) -> bool {
        self.schema_version == other.schema_version
            && self.contract_sha256 == other.contract_sha256
            // The review time is not part of the law: a later re-read of
            // the same evidence changes nothing a decision reads.
            && self.support == other.support
            && self.market.parameters_sha256 == other.market.parameters_sha256
            && self.market.shares_memory_basis(&other.market)
            && self.market.conditional_exposure.same_support(&other.market.conditional_exposure)
            && self.queue_filter_budget == other.queue_filter_budget
            && self.execution.same_execution_parameters(&other.execution)
    }

    /// Assemble a model; the identity is computed on first use.
    pub fn new(
        contract_sha256: String,
        market: MarketLaw,
        execution: ExecutionLaw,
        support: MarketSupport,
        review_at_ns: u64,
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
            review_at_ns,
            built_through,
            queue_filter_budget: None,
        }
    }
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != MODEL_SCHEMA_VERSION || !is_sha256(&self.contract_sha256) {
            return Err("unsupported model schema or contract identity".into());
        }
        if self.execution.fee_residual.observations > 0
            && self.execution.fee_residual.schedule.is_none()
        {
            return Err("booked-fee observations lack their official schedule identity".into());
        }
        self.market.validate()?;
        self.execution.validate()?;
        self.support.validate()?;
        self.built_through.validate()?;
        if let Some(budget) = &self.queue_filter_budget {
            budget.validate()?;
        }
        if !self.built_through.covers(&self.market.trained_through)
            || !self.built_through.covers(&self.market.conditional_exposure.through)
            || !self.built_through.covers(&self.execution.evidence.through)
            || self.market.qualification.as_ref().is_some_and(|proof| {
                !self.built_through.covers(&proof.scored_through)
            })
        {
            return Err("model evidence follows its publication cut".into());
        }
        if self.market.prehistory_cut.as_ref().is_some_and(|bound| {
            !self.built_through.covers(&bound.through)
        }) {
            return Err("model residual bound follows its publication cut".into());
        }
        if self.market.memory_initialization.as_ref().is_some_and(|initialization| {
            !self.built_through.covers(&initialization.through)
        }) {
            return Err("model memory initialization follows its publication cut".into());
        }
        if self.review_at_ns <= self.market.time_origin_ns {
            return Err("model evidence review must follow its clock origin".into());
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

/// Test support only (`cfg(test)` here, the `test-fixtures` feature for the
/// dev-dependencies of other crates; never a production path): the smallest
/// model that passes `Model::validate`. Its market law has the two
/// aggressor channels with no excitation and an intercept baseline, its
/// execution law no evidence beyond the cut (every learned component
/// Unknown), and its support every spread and Mark. Callers adjust the
/// public fields they test. Kept in step with `Model` by its owner.
#[cfg(any(test, feature = "test-fixtures"))]
impl Model {
    pub fn test_minimal(contract_sha256: String, instrument: &str, time_origin_ns: u64, review_at_ns: u64, through: Watermark) -> Result<Self> {
        use crate::joint::hawkes::{Channel, EventKind, MarkLaw};
        let features = MarketFeature::law(1).to_vec();
        let channel = |kind| Channel {
            kind, cap: 1.0, weights: MarketFeature::test_weights(), mark_scale: 1.0,
            marks: MarkLaw { bins: vec![], tail_start: 1, tail_probability: 1.0, tail_success: 0.5, tail_offset: 0, fit_events: 2.0, fit_tail_events: 1.0 },
        };
        let parameters = Parameters {
            beta: vec![1.0],
            excitation: vec![vec![vec![0.0]; 2]; 2],
            channels: vec![channel(EventKind::ConsumeAsk), channel(EventKind::ConsumeBid)],
        };
        let parameters_sha256 = crate::joint::controller::fingerprint(&parameters)?;
        let market = MarketLaw {
            time_origin_ns,
            instrument: instrument.into(),
            conditional_exposure: ConditionalExposureEvidence::empty(parameters_sha256.clone(), through.clone()),
            parameters,
            parameters_sha256,
            features,
            trained_through: through.clone(),
            qualification: None,
            memory_initialization: None,
            prehistory_cut: None,
        };
        let execution = ExecutionLaw {
            service: ConditionalServiceLaw::default(),
            queue_removal: None,
            price_residual: FillPriceResidualLaw::ZERO,
            fee_residual: FeeResidualLaw::ZERO,
            confirmation_latency: None,
            disposal_depth: None,
            touch_depth: None,
            report_delay: None,
            evidence: ExecutionEvidence {
                attempts: 0, fills: 0, partial_fills: 0, cancels: 0, rejections: 0,
                exposure_seconds: 0.0, touch_shifts: [0; 2], touch_shift_up: [0; 2],
                touch_shift_marks: Vec::new(), touch_shift_unresolved: 0,
                touch_exposure_seconds: 0.0, tracked_orders: 0, through: through.clone(),
            },
        };
        let support = MarketSupport {
            minimum_mark_ticks: 1,
            maximum_mark_ticks: i64::MAX / 2,
        };
        let model = Self::new(contract_sha256, market, execution, support, review_at_ns, through);
        model.validate()?;
        Ok(model)
    }
}

/// Test support only, like `Model::test_minimal`: a model with every law
/// the kernel needs to build non-flat rows (#406 rig, the end-to-end
/// counterexamples). Every number below is a test fixture constant, not a
/// production parameter and not a market estimate. It is shaped after the
/// final design §8 positive-opportunity example: one-lot prints on both
/// sides at one per second each, no excitation and no adverse price
/// response (the companion `PriceResponse::test_quoting`), commands
/// answered within 50 ms, so a quote inside or at a two-tick spread earns
/// the half spread on a fill. The trade mark laws have one bin of one lot
/// and no geometric tail (tail probability 0) so the aligned prints cover
/// their whole mass; that is a fixture setting, not a production rule.
/// The cut the caller forms must track the touch (a covered book) for
/// quotes at the best; the disposal depth law is absent (disposal then
/// prices at the tracked touch).
///
/// Derivation that a positive-B Post is reachable (read from the code, not
/// run: the maintainer allows `cargo check` only), with the rig's cut of
/// zero inventory, a covered book of about 5 lots at a two-tick spread,
/// the Official-Mark evidence holding `PriceResponse::test_quoting` with
/// no unavailability, a `maximum_seconds` of at least the evidence's
/// operating span (`OfficialMarkRiskEvidence::validate`: the response must
/// cover `(operating_end_ns − valid_from_ns)/1e9`), and nonempty receipt
/// pairs (each with its closing BBO and positive coverage), and a fee and
/// μ under which half a spread
/// per fill is worth more than its fee and risk:
/// 1. `ProductionLaw::from_model`: `built_through` covers the exposure cut
///    (both are `through`); `condition::build_evidence_rows` gets one
///    complete stay of 1000 s, so the coarse partition's one leaf has
///    exposure and a `ConditionRow::Built`; empty `events` keep the
///    multiplier 1. The price response's `market_parameters_sha256` is
///    this law's. Both channels are aggressor channels. The command phase
///    laws form (`PhaseLaw::of`: shares known, rejection and termination
///    0, the last point resolves all, so no tail bound is needed).
///    `ShiftLaw::of` has covered touch exposure (1000 s), no unresolved
///    frame and four whole-tick marks; `MarkUpdateLaw::of` reads the
///    rig's receipt pairs.
/// 2. `ProductionLaw::predict` at the cut and its successors:
///    queue removals and levels use `queue_removal` (positive level and
///    lot seconds) on the tracked touch; the Mark coordinate is present
///    (rig); `trades`: λ⁰ = 2·σ(0) = 1/s per channel, the one-lot bin has
///    all the mark mass (tail 0), `aligned_trade_shares(channel, 1)`
///    returns the one aligned mark with no unresolved share, ordinary 1
///    lot, the touch unchanged, so the trade row resolves; the own
///    order's service uses `allocation_probability` (public base p = 1
///    without a private row); `shifts` uses the four marks, including the
///    one-side-away marks a vacated best needs, with `touch_depth`
///    (5 lots, both sides and directions) for the new level; `commands`
///    uses the phase laws for the Post in flight; `reports` uses
///    `report_delay` (immediate) for own fills.
/// 3. Stage and value: a Post at or inside the spread is installed at its
///    effect (`market_events::installation`: inside the spread nothing is
///    ahead; at the best the tracked touch lots are ahead), filled by
///    one-lot prints at 1/s after the queue ahead is served, earning half
///    the spread less the fee, with no mean price jump (the response has
///    zero jumps) and no excitation; the inventory then reverts through the
///    same laws. Against Keep (no order), A(Post) is the discounted half
///    spread less fees and risk, positive under the rig's fee and μ, and
///    ε_num is the solver's arithmetic error, so B = A − ε_num > 0.
/// Where the rig's cut or configuration departs from these conditions, the
/// step named above is where the row turns Unknown.
#[cfg(any(test, feature = "test-fixtures"))]
impl Model {
    pub fn test_quoting(
        contract_sha256: String, instrument: &str, time_origin_ns: u64, review_at_ns: u64, through: Watermark, tick_atoms: i64, lot_atoms: i64,
    ) -> Result<Self> {
        use crate::joint::hawkes::{Channel, EventKind, MarkBin, MarkLaw};
        if tick_atoms <= 0 || lot_atoms <= 0 {
            return Err("fixture units must be positive".into());
        }
        let mut model = Self::test_minimal(contract_sha256, instrument, time_origin_ns, review_at_ns, through.clone())?;
        // One-lot prints, no tail; baseline cap 2/s gives λ = 2·σ(0) = 1/s.
        let channel = |kind| Channel {
            kind, cap: 2.0, weights: MarketFeature::test_weights(), mark_scale: 1.0,
            marks: MarkLaw {
                bins: vec![MarkBin { lower: 1, upper: 1, offset: 0, probability: 1.0 }],
                tail_start: 2, tail_probability: 0.0, tail_success: 0.5, tail_offset: 0, fit_events: 2.0, fit_tail_events: 1.0,
            },
        };
        model.market.parameters.channels = vec![channel(EventKind::ConsumeAsk), channel(EventKind::ConsumeBid)];
        model.market.parameters_sha256 = crate::joint::controller::fingerprint(&model.market.parameters)?;
        // 1000 covered seconds at the empty memory.
        model.market.conditional_exposure = ConditionalExposureEvidence {
            partition: None,
            parameters_sha256: model.market.parameters_sha256.clone(),
            through: through.clone(),
            covered_seconds: 1000.0,
            complete: true,
            points: vec![ConditionExposurePoint {
                memory: vec![vec![0.0]; 2], features: MarketFeature::test_values(), seconds: 1000.0, events: Vec::new(),
            }].into(),
        };
        // Every command answered: half by 10 ms, all by 50 ms; no refusal.
        let points = vec![
            ConfirmationLatencyPoint { seconds: 0.01, point: 0.5, mean_seconds: 0.005, variance: 0.0 },
            ConfirmationLatencyPoint { seconds: 0.05, point: 1.0, mean_seconds: 0.03, variance: 0.0 },
        ];
        let basis = CommandLawBasis {
            source: CommandLawSource::CalibratedChannelResponseClock,
            channel_samples: 10, own_samples: 10, hazard_ratio: 1.0, local_samples: 0,
            outcome_share_known: true, rejection_share: Some(0.0), termination_share: Some(0.0),
            rejection_source: ShareSource::OwnAnswers,
        };
        model.execution.confirmation_latency = Some(ConfirmationLatencyLaw {
            operations: [points.clone(), points.clone(), points.clone()],
            answered: [points.clone(), points.clone(), points],
            basis: [basis.clone(), basis.clone(), basis],
            ..ConfirmationLatencyLaw::default()
        });
        // External lots leave the best at 0.01/lot/s and join at 0.01 lot/s.
        model.execution.queue_removal = Some(QueueRemovalLaw {
            per_lot_second: [0.01; 2],
            ahead_odds: 1.0,
            evidence: QueueRemovalEvidence {
                entry_cohorts: std::sync::Arc::from(Vec::new()),
                removed_lots: [10.0; 2], lot_seconds: [1000.0; 2],
                added_lots: [10.0; 2], level_seconds: [1000.0; 2],
                depth: Vec::new(),
                reached_generations: 0, unreached_generations: 0, informative_generations: 0,
                odds_score: 0.0, odds_information: 0.0,
                information: CalibrationInformation {
                    prior_information: 0.0, prior_vector: 0.0, information: 0.0, vector: 0.0,
                    forgetting_per_second: 0.0, labels: 0,
                },
            },
        });
        // A new best level holds 5 external lots.
        let five = || vec![(5_u64, 1.0)];
        model.execution.touch_depth = Some(TouchDepthLaw {
            lot_atoms,
            after_shift: [[five(), five()], [five(), five()]],
            observations: [[10; 2]; 2],
        });
        // Own fills are reported with their print.
        model.execution.report_delay = Some(ReportDelayLaw { reports: 10, immediate: 10, delayed_seconds: 0.0 });
        // Touch shifts over 1000 s: either side one tick away or back.
        model.execution.evidence.touch_exposure_seconds = 1000.0;
        model.execution.evidence.touch_shifts = [2, 2];
        model.execution.evidence.touch_shift_up = [1, 1];
        model.execution.evidence.touch_shift_marks = vec![
            ([-tick_atoms, 0], 1), ([0, -tick_atoms], 1), ([0, tick_atoms], 1), ([tick_atoms, 0], 1),
        ];
        model.execution.evidence.touch_shift_marks.sort();
        // The FIFO filter admits every expansion: a fixture, not a measured
        // budget.
        model.queue_filter_budget = Some(QueueFilterBudget { states: u64::MAX, work: u64::MAX });
        model.validate()?;
        Ok(model)
    }
}

#[cfg(test)]
mod fixture_tests {
    use super::*;

    /// The minimal model validates and has an identity.
    #[test]
    fn the_minimal_model_validates() {
        let through = Watermark { sequence: 1, chain_sha256: "0".repeat(64) };
        let model = Model::test_minimal("a".repeat(64), "TEST", 1_000, 2_000_000_000, through.clone()).unwrap();
        model.validate().unwrap();
        assert!(is_sha256(&model.sha256().unwrap()));
        let quoting = Model::test_quoting("a".repeat(64), "TEST", 1_000, 2_000_000_000, through, 10, 1_000).unwrap();
        quoting.validate().unwrap();
        assert!(quoting.execution.confirmation_latency.is_some() && quoting.execution.touch_depth.is_some());
    }
}
