//! Same-K weak first-arrival enclosures for stationary jumps and exact timer
//! endpoints. A weak enclosure is not in itself a mesh-action error bound.
use super::{
    Affine, JointKernel, JointPosterior, enclosure::FieldEnclosure,
};
use crate::{
    Result,
    joint::{
        parametric::{OrderPending, SideState},
        qvi::{SparseOutcome, cell_enclosure::Interval},
    },
};

pub(super) const WAIT_PROOF_VERSION: &str = "joint-wait-stopped-reward-v8-resting-inventory";
mod mark_gain;

struct DeterministicTimer {
    // Exact endpoint except for accrued wealth, which is integrated separately.
    endpoint: JointPosterior,
    reward: Interval,
}

/// Oriented, inclusive coordinate barrier. The endpoint interval (when used)
/// is in the original coordinate units, not in signed distance to the barrier.
#[derive(Debug, Clone, Copy)]
pub enum CoordinateBarrier {
    AtLeast { axis: usize, level: f64 },
    AtMost { axis: usize, level: f64 },
}

/// Densities w.r.t. receipt-time seconds and the observed discrete mark. The
/// hit is pre-reset: a jump at receipt is not a continuous first passage.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkedBoundaryEvidence {
    pub packet: super::ObservationIdentity,
    pub label: String,
    pub duration_seconds: Interval,
    /// CDF at offsets strictly before receipt, conditional on this very
    /// packet at the full horizon (NOT on a packet received at each knot).
    pub hit_by_given_receipt: FirstHitClock,
    pub hit_and_receipt_density: Interval,
    pub receipt_density: Interval,
}

/// Marginal packet density from the represented prior; no assertion about
/// the distribution of its reset state or a future policy.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkedPacketDensity {
    pub packet: super::ObservationIdentity,
    pub label: String,
    pub origin_seconds: f64,
    pub duration_seconds: Interval,
    pub per_second: Interval,
    /// (post-receipt physical catalog mode, post-receipt theta, joint density).
    pub destinations: Vec<(usize, usize, Interval)>,
    pub unresolved_upper_per_second: f64,
    /// Signed first moment of the wealth increment on the packet reset only,
    /// weighted by its receipt-time density.
    pub jump_wealth_density: Option<Interval>,
    /// Upper bound for total absolute running and hidden jump rewards before
    /// receipt, weighted by packet density. Excludes continuous mark P&L.
    #[serde(deserialize_with = "crate::joint::qvi::required_report_option")]
    pub pre_receipt_activity_upper_per_second: Option<f64>,
    /// Historical wealth, this leg's hidden/running/mark increments and the
    /// selected packet reset, in money units times density.
    #[serde(deserialize_with = "crate::joint::qvi::required_report_option")]
    pub accrued_wealth_density: Option<Interval>,
    /// Same cumulative functional except that the continuous inventory-mark
    /// integral stops at the first nonpositive mark. All other legs are those
    /// of K. Not the value of a liquidation policy at that boundary.
    #[serde(deserialize_with = "crate::joint::qvi::required_report_option")]
    pub accrued_with_stopped_mark_density: Option<Interval>,
}

impl MarkedPacketDensity {
    /// Probability of a union of destination strata after this same packet.
    /// This is a marginal, not an endpoint measure for the next filter step.
    pub fn destination_probability(
        &self,
        mut includes: impl FnMut(usize, usize) -> bool,
    ) -> Result<Interval> {
        self.validate()?;
        if self.per_second.lower <= 0.0 {
            return Err("packet posterior needs positive evidence".into());
        }
        let zero = Interval::point(0.0);
        let mut yes = zero;
        let mut no = zero;
        for &(m, j, d) in &self.destinations {
            let sum = if includes(m, j) { &mut yes } else { &mut no };
            *sum = sum.add(d)?;
        }
        let tail = Interval {
            lower: 0.0,
            upper: self.unresolved_upper_per_second,
        };
        let event = conditional_subevent(yes.add(tail)?, self.per_second)?;
        let complement = Interval::point(1.0).sub(conditional_subevent(no.add(tail)?, self.per_second)?)?;
        intersect_probability(Interval {
            lower: event.lower.max(complement.lower),
            upper: event.upper.min(complement.upper),
        })
    }

    pub(super) fn validate(&self) -> Result<()> {
        self.duration_seconds.validate()?;
        self.per_second.validate()?;
        if let Some(moment) = self.jump_wealth_density {
            moment.validate()?;
        }
        if let Some(moment) = self.accrued_wealth_density {
            moment.validate()?;
        }
        if let Some(moment) = self.accrued_with_stopped_mark_density {
            moment.validate()?;
        }
        if self
            .pre_receipt_activity_upper_per_second
            .is_some_and(|v| !v.is_finite() || v < 0.0)
        {
            return Err("invalid pre-receipt activity moment".into());
        }
        if self.label.is_empty()
            || !self.origin_seconds.is_finite()
            || self.duration_seconds.lower < 0.0
            || self.per_second.lower < 0.0
            || !self.unresolved_upper_per_second.is_finite()
            || self.unresolved_upper_per_second < 0.0
        {
            return Err("invalid marked packet units or time".into());
        }
        let mut total = Interval {
            lower: 0.0,
            upper: self.unresolved_upper_per_second,
        };
        let mut previous = None;
        for &(m, j, d) in &self.destinations {
            if d.lower < 0.0 || previous.is_some_and(|k| k >= (m, j)) {
                return Err("invalid marked destination stratum".into());
            }
            previous = Some((m, j));
            total = total.add(d)?;
        }
        if total.lower > self.per_second.upper || total.upper < self.per_second.lower {
            return Err("marked destination mass disagrees with packet density".into());
        }
        Ok(())
    }
}

struct PacketPartition {
    cells: std::collections::BTreeMap<(usize, usize), Interval>,
    unresolved: f64,
    jump_wealth_density: Option<Interval>,
    pre_wealth: Option<Interval>,
    full_mark: Option<Interval>,
    stopped_mark: Option<Interval>,
    activity: Option<Interval>,
}
impl Default for PacketPartition {
    fn default() -> Self {
        Self {
            cells: Default::default(),
            unresolved: 0.0,
            jump_wealth_density: Some(Interval::point(0.0)),
            pre_wealth: Some(Interval::point(0.0)),
            full_mark: Some(Interval::point(0.0)),
            stopped_mark: Some(Interval::point(0.0)),
            activity: Some(Interval::point(0.0)),
        }
    }
}
impl PacketPartition {
    fn add(&mut self, key: (usize, usize), d: Interval, capacity: usize) -> Result<()> {
        if d.upper == 0.0 {
            return Ok(());
        }
        let d = Interval {
            lower: d.lower.max(0.0),
            ..d
        };
        if self.cells.len() >= capacity && !self.cells.contains_key(&key) {
            return self.omit(d);
        }
        let value = self.cells.entry(key).or_insert(Interval::point(0.0));
        *value = value.add(d)?;
        value.lower = value.lower.max(0.0);
        Ok(())
    }
    fn omit(&mut self, d: Interval) -> Result<()> {
        self.unresolved = Interval::point(self.unresolved)
            .add(Interval::point(d.upper))?
            .upper;
        Ok(())
    }
    fn finish(
        self,
        packet: &super::JointObservation,
        label: &str,
        origin_seconds: f64,
        duration_seconds: Interval,
        per_second: Interval,
    ) -> Result<MarkedPacketDensity> {
        let base = self
            .pre_wealth
            .zip(self.jump_wealth_density)
            .and_then(|(a, b)| a.add(b).ok());
        let total = |mark| base.and_then(|v| v.add(mark?).ok());
        let d = MarkedPacketDensity {
            packet: packet.identity().ok_or("missing receipt identity")?.clone(),
            label: label.into(),
            origin_seconds,
            duration_seconds,
            per_second,
            destinations: self
                .cells
                .into_iter()
                .map(|((m, j), v)| (m, j, v))
                .collect(),
            unresolved_upper_per_second: self.unresolved,
            jump_wealth_density: self.jump_wealth_density,
            pre_receipt_activity_upper_per_second: self.activity.map(|v| v.upper),
            accrued_wealth_density: total(self.full_mark),
            accrued_with_stopped_mark_density: total(self.stopped_mark),
        };
        d.validate()?;
        Ok(d)
    }
}
// A subevent density is at most its evidence density. Apply this constraint
// before division so an uninformative upper ratio cannot overflow.
pub(super) fn conditional_subevent(hit: Interval, evidence: Interval) -> Result<Interval> {
    hit.validate()?;
    evidence.validate()?;
    if hit.upper < 0.0 || evidence.lower <= 0.0 || hit.lower > evidence.upper {
        return Err("inconsistent subevent or evidence interval".into());
    }
    let ratio = |a, b| Interval::point(a).div_positive(Interval::point(b));
    intersect_probability(Interval {
        lower: ratio(hit.lower.max(0.0), evidence.upper)?.lower,
        upper: if hit.upper >= evidence.lower {
            1.0
        } else {
            ratio(hit.upper, evidence.lower)?.upper
        },
    })
}

impl MarkedBoundaryEvidence {
    pub fn conditional_probability(&self) -> Result<Interval> {
        let hit = self.hit_and_receipt_density;
        let evidence = self.receipt_density;
        self.hit_by_given_receipt.validate()?;
        self.duration_seconds.validate()?;
        if self.label.is_empty()
            || self
                .hit_by_given_receipt
                .knots
                .last()
                .is_none_or(|(s, _)| *s >= self.duration_seconds.lower)
        {
            return Err("marked boundary lacks consistent positive density evidence".into());
        }
        let mut p = conditional_subevent(hit, evidence)?;
        if let Some((_, last)) = self.hit_by_given_receipt.knots.last() {
            p.lower = p.lower.max(last.lower);
        }
        p.validate()?;
        Ok(p)
    }
}

/// Forward probability of at least one receipt on a single propagation leg.
/// The duration interval encloses conversion of the canonical elapsed time.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardReceiptProbability {
    /// Fingerprint of the input posterior and any retained FSP enclosure.
    pub prior_fingerprint: String,
    pub flow: String,
    pub origin_seconds: f64,
    pub duration_seconds: Interval,
    pub probability: Interval,
}

impl ForwardReceiptProbability {
    pub(super) fn validate(&self) -> Result<()> {
        self.duration_seconds.validate()?;
        self.probability.validate()?;
        if self.prior_fingerprint.is_empty()
            || self.flow.is_empty()
            || !self.origin_seconds.is_finite()
            || self.duration_seconds.lower < 0.0
            || self.probability.lower < 0.0
            || self.probability.upper > 1.0
        {
            return Err("invalid forward first-receipt probability or time".into());
        }
        Ok(())
    }
}

/// Cumulative *subprobability* of hitting before receipt; the missing mass
/// is not assigned to the last bin. Knots are offsets from the same prior.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirstHitClock {
    pub origin_seconds: f64,
    pub knots: Vec<(f64, Interval)>,
}
impl FirstHitClock {
    pub(super) fn validate(&self) -> Result<()> {
        if !self.origin_seconds.is_finite() || self.knots.first().map(|k| k.0) != Some(0.0) {
            return Err("invalid boundary clock origin".into());
        }
        let mut prev = None;
        for &(t, p) in &self.knots {
            p.validate()?;
            if !t.is_finite()
                || p.lower < 0.0
                || p.upper > 1.0
                || prev.is_some_and(|(s, q): (f64, Interval)| {
                    t <= s || p.lower < q.lower || p.upper < q.upper
                })
            {
                return Err("invalid cumulative boundary clock".into());
            }
            prev = Some((t, p));
        }
        Ok(())
    }
    /// Index zero denotes the atom at the origin; subsequent bins are (s,t].
    pub fn bin_mass(&self, index: usize) -> Result<Interval> {
        let &(_, p) = self.knots.get(index).ok_or("unknown first-hit time bin")?;
        if index == 0 {
            Ok(p)
        } else {
            intersect_probability(p.sub(self.knots[index - 1].1)?)
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum PathQuery {
    Coordinate {
        barrier: CoordinateBarrier,
        endpoint: Option<Interval>,
        silent_through_horizon: bool,
    },
    AccountLimits {
        include_financial: bool,
        silent_through_horizon: bool,
    },
}

#[derive(Clone, Copy)]
enum ReceiptWeight<'a> {
    Immediate {
        label: &'a str,
        payload: &'a [(usize, f64)],
    },
    Delivery {
        packet: super::DeliveryPacket<'a>,
        slot_cap: f64,
    },
}

impl JointKernel<'_> {
    /// CDF of the first receipt by this horizon, conditional on the supplied
    /// represented prior. This is a marginal of the event clock, not a
    /// boundary-before-receipt law or a certificate for the post-receipt state.
    pub fn conditional_first_receipt_probability(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: f64,
    ) -> Result<Interval> {
        self.law.validate(self.model)?;
        self.model.validate_joint(self.law, prior)?;
        if !duration.is_finite() || duration < 0.0 {
            return Err("invalid first-receipt horizon".into());
        }
        if duration == 0.0 {
            return Ok(Interval::point(0.0));
        }
        intersect_probability(Interval::point(1.0).sub(self.silent_pdmp_enclosure(
            prior,
            flow,
            Interval::point(duration),
        )?)?)
    }

    /// Bracket silence without freezing Hawkes rates at the mesh endpoint.
    /// Before the first hidden jump, deterministic coordinates have path
    /// tubes; stochastic baseline features use uniform bounds on all paths.
    /// After that jump its entire residual mass may survive or emit;
    /// no independence between the resulting physical state and receipt is used.
    pub(super) fn silent_pdmp_enclosure(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: Interval,
    ) -> Result<Interval> {
        self.pdmp_weighted_path(prior, flow, duration, None, None, &mut [])
            .map(|(_, silence)| silence)
    }

    /// Probability of crossing before the first receipt, by `duration`. With
    /// an endpoint band, ask the stronger joint question: crossing, *no*
    /// receipt through the horizon, and endpoint inside the closed band.
    /// A later jump may change the state or the variance; its probability is
    /// explicitly allowed, never treated as an independent Gaussian endpoint.
    pub fn conditional_coordinate_first_hit(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: f64,
        barrier: CoordinateBarrier,
        silent_endpoint: Option<Interval>,
    ) -> Result<Interval> {
        self.coordinate_hit_and_evidence(
            prior,
            flow,
            Interval::point(duration),
            barrier,
            silent_endpoint,
            silent_endpoint.is_some(),
        )
        .map(|(mass, _)| mass)
    }

    /// Posterior probability of crossing during a complete silence interval,
    /// optionally restricted to a terminal coordinate band on that same path.
    pub fn coordinate_hit_given_silence(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: f64,
        barrier: CoordinateBarrier,
        endpoint: Option<Interval>,
    ) -> Result<Interval> {
        self.hit_given_silence_window(prior, flow, Interval::point(duration), barrier, endpoint)
            .map(|(posterior, _)| posterior)
    }

    pub(super) fn hit_given_silence_window(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: Interval,
        barrier: CoordinateBarrier,
        endpoint: Option<Interval>,
    ) -> Result<(Interval, Interval)> {
        let (mass, evidence) =
            self.coordinate_hit_and_evidence(prior, flow, duration, barrier, endpoint, true)?;
        if evidence.lower <= 0.0 {
            return Err("silent boundary posterior lacks a positive evidence lower bound".into());
        }
        Ok((
            intersect_probability(mass.div_positive(evidence)?)?,
            evidence,
        ))
    }

    fn coordinate_hit_and_evidence(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: Interval,
        barrier: CoordinateBarrier,
        endpoint: Option<Interval>,
        silent_through_horizon: bool,
    ) -> Result<(Interval, Interval)> {
        self.law.validate(self.model)?;
        self.model.validate_joint(self.law, prior)?;
        if let Some(band) = endpoint {
            band.validate()?;
        }
        let (axis, level) = match barrier {
            CoordinateBarrier::AtLeast { axis, level }
            | CoordinateBarrier::AtMost { axis, level } => (axis, level),
        };
        duration.validate()?;
        if duration.lower < 0.0
            || !level.is_finite()
            || axis < self.model.hidden_states - 1
            || axis >= self.model.dimension
        {
            return Err("invalid continuous first-hit horizon, level or physical axis".into());
        }
        self.pdmp_weighted_path(
            prior,
            flow,
            duration,
            Some(PathQuery::Coordinate {
                barrier,
                endpoint,
                silent_through_horizon,
            }),
            None,
            &mut [],
        )
    }

    /// Each CDF is evaluated from the original joint prior, never by
    /// restarting a surviving Gaussian at a time-bin boundary. Monotonicity
    /// only tightens the resulting enclosures; bin masses are correlated.
    pub fn coordinate_hit_clock(
        &self,
        prior: &JointPosterior,
        flow: &str,
        barrier: CoordinateBarrier,
        offsets: &[f64],
    ) -> Result<FirstHitClock> {
        self.hit_clock_and_silence(prior, flow, barrier, offsets)
            .map(|v| v.0)
    }
    pub(super) fn hit_clock_and_silence(
        &self,
        prior: &JointPosterior,
        flow: &str,
        barrier: CoordinateBarrier,
        offsets: &[f64],
    ) -> Result<(FirstHitClock, Interval)> {
        self.partition_clock(
            prior,
            flow,
            PathQuery::Coordinate {
                barrier,
                endpoint: None,
                silent_through_horizon: false,
            },
            offsets,
        )
    }
    /// First prospective violation of the mandate's quantity, holding-time or
    /// exposure-time limit, before receipt. This is not all-account path risk.
    pub fn inventory_limit_hit_clock(
        &self,
        prior: &JointPosterior,
        flow: &str,
        offsets: &[f64],
    ) -> Result<FirstHitClock> {
        self.partition_clock(
            prior,
            flow,
            PathQuery::AccountLimits {
                include_financial: false,
                silent_through_horizon: false,
            },
            offsets,
        )
        .map(|v| v.0)
    }
    /// Union, on the same physical branch, of margin, maximum loss,
    /// protected wealth, quantity, holding and exposure mandate breaches.
    pub fn account_limit_hit_clock(
        &self,
        prior: &JointPosterior,
        flow: &str,
        offsets: &[f64],
    ) -> Result<FirstHitClock> {
        self.partition_clock(
            prior,
            flow,
            PathQuery::AccountLimits {
                include_financial: true,
                silent_through_horizon: false,
            },
            offsets,
        )
        .map(|v| v.0)
    }
    fn partition_clock(
        &self,
        prior: &JointPosterior,
        flow: &str,
        query: PathQuery,
        offsets: &[f64],
    ) -> Result<(FirstHitClock, Interval)> {
        if offsets.len() > self.law.maximum_observations
            || offsets.first() != Some(&0.0)
            || offsets.iter().any(|x| !x.is_finite())
            || offsets.windows(2).any(|w| w[0] >= w[1])
        {
            return Err("invalid first-hit time partition or capacity".into());
        }
        let initial = match query {
            PathQuery::Coordinate {
                barrier,
                endpoint,
                silent_through_horizon,
            } => {
                self.coordinate_hit_and_evidence(
                    prior,
                    flow,
                    Interval::point(0.0),
                    barrier,
                    endpoint,
                    silent_through_horizon,
                )?
                .0
            }
            PathQuery::AccountLimits { .. } => {
                self.law.validate(self.model)?;
                self.model.validate_joint(self.law, prior)?;
                self.pdmp_path_enclosure(prior, flow, 0.0, Some(query))?.0
            }
        };
        let mut knots = Vec::with_capacity(offsets.len());
        knots.push((0.0, initial));
        let mut lower = initial.lower;
        let mut silence = Interval::point(1.0);
        for &t in &offsets[1..] {
            let (mut p, s) = self.pdmp_path_enclosure(prior, flow, t, Some(query))?;
            lower = lower.max(p.lower);
            p.lower = lower;
            knots.push((t, p));
            silence = s;
        }
        let mut upper = 1.0_f64;
        for (_, p) in knots.iter_mut().rev() {
            upper = upper.min(p.upper);
            p.upper = upper;
        }
        let clock = FirstHitClock {
            origin_seconds: prior.time,
            knots,
        };
        clock.validate()?;
        Ok((clock, silence))
    }

    fn pdmp_path_enclosure(
        &self,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
        query: Option<PathQuery>,
    ) -> Result<(Interval, Interval)> {
        self.pdmp_weighted_path(prior, flow, Interval::point(dt), query, None, &mut [])
    }

    pub(super) fn account_hit_given_silence(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: Interval,
    ) -> Result<(Interval, Interval)> {
        let (joint, evidence) = self.pdmp_weighted_path(
            prior,
            flow,
            duration,
            Some(PathQuery::AccountLimits {
                include_financial: true,
                silent_through_horizon: true,
            }),
            None,
            &mut [],
        )?;
        Ok((
            intersect_probability(joint.div_positive(evidence)?)?,
            evidence,
        ))
    }

    fn receipt_weight<'b>(
        &self,
        prior: &JointPosterior,
        flow: &str,
        observation: &'b super::JointObservation,
        payload: &'b [(usize, f64)],
    ) -> Result<(&'b str, ReceiptWeight<'b>)> {
        Ok(
            if let Some(packet) = super::DeliveryPacket::decode(self.law, prior, observation)? {
                if !payload.is_empty() {
                    return Err("delivery has no separately certified coordinate payload".into());
                }
                (
                    packet.label(),
                    ReceiptWeight::Delivery {
                        packet,
                        slot_cap: packet.per_slot_cap(self.law),
                    },
                )
            } else if let super::JointObservation::Other { label, .. } = observation {
                if !payload.is_empty() {
                    self.validate_atomic_mark_rows(flow, label, payload)?;
                }
                (
                    label.as_str(),
                    ReceiptWeight::Immediate {
                        label: super::observed_joint_label(label),
                        payload,
                    },
                )
            } else {
                return Err("no marked receipt clock for this observation".into());
            },
        )
    }

    pub(super) fn packet_density(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: Interval,
        observation: &super::JointObservation,
        payload: &[(usize, f64)],
    ) -> Result<MarkedPacketDensity> {
        let (label, weight) = self.receipt_weight(prior, flow, observation, payload)?;
        let mut partition = PacketPartition::default();
        let (_, density) = self.pdmp_weighted_path(
            prior,
            flow,
            duration,
            None,
            Some((weight, &mut partition)),
            &mut [],
        )?;
        partition.finish(observation, label, prior.time, duration, density)
    }

    pub(super) fn boundary_at_receipt(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: Interval,
        observation: &super::JointObservation,
        payload: &[(usize, f64)],
        query: PathQuery,
    ) -> Result<(MarkedBoundaryEvidence, MarkedPacketDensity)> {
        let identity = observation
            .identity()
            .ok_or("boundary query requires an identified receipt")?;
        let (label, weight) = self.receipt_weight(prior, flow, observation, payload)?;
        if !matches!(
            query,
            PathQuery::Coordinate {
                silent_through_horizon: true,
                endpoint: None,
                ..
            } | PathQuery::AccountLimits {
                silent_through_horizon: true,
                ..
            }
        ) {
            return Err(
                "marked boundary needs a pre-receipt crossing on the complete survival leg".into(),
            );
        }
        let mut knots = vec![(0.0, Interval::point(0.0))];
        let mid = duration.lower * 0.5;
        if self.law.maximum_observations >= 3 && mid > 0.0 && mid < duration.lower {
            knots.push((mid, Interval::point(0.0)));
        }
        let mut partition = PacketPartition::default();
        let (hit_and_receipt_density, receipt_density) = self.pdmp_weighted_path(
            prior,
            flow,
            duration,
            Some(query),
            Some((weight, &mut partition)),
            &mut knots,
        )?;
        if receipt_density.lower <= 0.0 {
            return Err("marked boundary lacks a positive evidence density lower bound".into());
        }
        let mut upper = conditional_subevent(hit_and_receipt_density, receipt_density)?.upper;
        for (_, density) in knots.iter_mut().rev() {
            *density = conditional_subevent(*density, receipt_density)?;
            upper = upper.min(density.upper);
            density.upper = upper;
        }
        let mut lower = 0.0_f64;
        for (_, p) in &mut knots {
            lower = lower.max(p.lower);
            p.lower = lower;
        }
        let evidence = MarkedBoundaryEvidence {
            packet: identity.clone(),
            label: label.to_owned(),
            duration_seconds: duration,
            hit_by_given_receipt: FirstHitClock {
                origin_seconds: prior.time,
                knots,
            },
            hit_and_receipt_density,
            receipt_density,
        };
        evidence.conditional_probability()?;
        Ok((
            evidence,
            partition.finish(observation, label, prior.time, duration, receipt_density)?,
        ))
    }

    fn pdmp_weighted_path(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: Interval,
        query: Option<PathQuery>,
        mut marked: Option<(ReceiptWeight<'_>, &mut PacketPartition)>,
        earlier: &mut [(f64, Interval)],
    ) -> Result<(Interval, Interval)> {
        use super::enclosure::FieldEnclosure;
        let mark_weight = marked.as_ref().map(|v| v.0);
        duration.validate()?;
        if duration.lower < 0.0 {
            return Err("negative path horizon".into());
        }
        let dt = duration.upper;
        let survival = |r| -> Result<Interval> {
            let p = stopped_clock(r, dt)?.0;
            if duration.lower == dt {
                return Ok(p);
            }
            Ok(Interval {
                lower: p.lower,
                upper: stopped_clock(r, duration.lower)?.0.upper,
            })
        };
        let zero = Interval::point(0.0);
        let one = Interval::point(1.0);
        let prior_mass = super::evolution::represented_mass(&prior.branches)?;
        let mode_scope = std::cell::OnceCell::new();
        let held_modes = || mode_scope.get_or_init(|| self.held_flow_modes(prior, flow));
        let slot_birth_rate = std::cell::OnceCell::new();
        let births_per_second = || {
            slot_birth_rate.get_or_init(|| {
                self.delivery_slot_birth_rate_on(flow, held_modes().as_ref().ok()?.iter().copied())
            })
        };
        let immediate_rate = std::cell::OnceCell::new();
        let immediate_cap = |label| {
            *immediate_rate.get_or_init(|| {
                super::projection::immediate_mark_rate_on(
                    self.model,
                    flow,
                    label,
                    held_modes().as_ref().ok()?.iter().copied(),
                )
            })
        };
        let unseen_jump = std::cell::OnceCell::new();
        let tail_activity = std::cell::OnceCell::new();
        let tail_mark = std::cell::OnceCell::new();
        let max_slot_burst = std::cell::OnceCell::new();
        let slot_growth = std::cell::OnceCell::new();
        let mut mixture = zero;
        let mut silence_sum = zero;
        for branch in &prior.branches {
            if branch.mass == 0.0 {
                continue;
            }
            // No-event hazards and crossing laws below start at the same
            // physical anchor. A numerical representative of a wider carried
            // path tube is not an exact initial position for either law.
            if let Some(resources) = &branch.path_risk {
                if resources.at_seconds != prior.time
                    || !resources.has_physical_coordinate_support()
                    || resources
                        .physical_coordinate_tube
                        .as_ref()
                        .is_some_and(|tube| {
                            tube.len() != branch.state.coordinates.len()
                                || tube
                                    .iter()
                                    .zip(&branch.state.coordinates)
                                    .skip(self.model.hidden_states - 1)
                                    .any(|(v, x)| *v != Interval::point(*x))
                        })
                {
                    return Err(
                        "PDMP path rate lacks matching initial physical coordinate support".into(),
                    );
                }
            }
            let f = self.model.joint_flow(&branch.state, flow)?;
            if f.scheduled.is_some() {
                return Err("scheduled observation has no PDMP receipt clock".into());
            }
            let gaussian_axes = super::gaussian::affine_uncertain_axes(
                f,
                self.model.hidden_states - 1,
                self.model.dimension,
                branch.covariance.as_ref(),
            )
            .ok_or("silence enclosure lacks an affine additive-noise block")?;
            let theta_sum = branch
                .theta
                .masses
                .iter()
                .try_fold(zero, |sum, &x| sum.add(Interval::point(x)))?;
            for (i, &weight) in branch.theta.masses.iter().enumerate() {
                if weight == 0.0 {
                    continue;
                }
                let point = self.model.joint_point(branch, i, 1.0)?;
                // Direct endpoint enclosures from the same no-jump anchor. Autonomous
                // nonexpanding scalar flows are monotone, so the endpoint hull is
                // a whole-panel enclosure. Gaussian axes are never clipped to it.
                let axis_endpoint = |axis: usize, t: f64| -> Result<Interval> {
                    let x = point.state.coordinates[axis];
                    // Rate and reward enclosures receive gaussian_axes separately
                    // and bound their dependence over the entire real line.
                    if axis < self.model.hidden_states - 1 || gaussian_axes.contains(&axis) {
                        return Ok(Interval::point(x));
                    }
                    let drift = &f.drift[axis];
                    let slope = drift
                        .own_axis_slope(axis)
                        .filter(|s| *s <= 0.0)
                        .ok_or("PDMP silence requires autonomous nonexpanding affine drift")?;
                    if t == 0.0 || (slope == 0.0 && drift.intercept == 0.0) {
                        return Ok(Interval::point(x));
                    }
                    let (decay, elapsed) = stopped_clock(Interval::point(-slope), t)?;
                    let mut v = Interval::point(x)
                        .mul(decay)?
                        .add(Interval::point(drift.intercept).mul(elapsed)?)?;
                    if x >= 0.0 && drift.intercept >= 0.0 {
                        v.lower = v.lower.max(0.0);
                    }
                    Ok(v)
                };
                let endpoint = |t: f64| -> Result<Vec<Interval>> {
                    (0..self.model.dimension)
                        .map(|axis| axis_endpoint(axis, t))
                        .collect()
                };
                let hull = |a: &[Interval], b: &[Interval]| -> Vec<Interval> {
                    a.iter()
                        .zip(b)
                        .map(|(a, b)| Interval {
                            lower: a.lower.min(b.lower),
                            upper: a.upper.max(b.upper),
                        })
                        .collect()
                };
                let start = endpoint(0.0)?;
                let end = endpoint(dt)?;
                let tube = hull(&start, &end);
                let mut row = PacketPartition::default();
                let rates = |tube: &[Interval],
                             mut end_row: Option<&mut PacketPartition>|
                 -> Result<(Interval, Interval, Interval)> {
                    let rate = |field: &Affine| -> Result<Interval> {
                        match field.enclose_with_unbounded_axes(tube, &gaussian_axes)? {
                        FieldEnclosure::Known(r) if r.lower >= 0.0 => Ok(r),
                        // Outward rounding at zero can include a negative ulp.
                        // Only intersect with the structural sign of a positive
                        // sum of marked Hawkes intensities, not arbitrary fields.
                        FieldEnclosure::Known(r) if r.upper >= 0.0 && field.intercept >= 0.0 && field.coefficients.iter().all(|&c| c == 0.0) && field.nonlinear.iter().all(|term| matches!(term, super::Nonlinear::HawkesMark {weight,..} if *weight >= 0.0)) => Ok(Interval {lower:0.0, upper:r.upper}),
                        other => Err(format!(
                            "PDMP rate is not enclosed as nonnegative: {other:?}"
                        )),
                    }
                    };
                    let mut hidden = zero;
                    let mut receipt = zero;
                    let mut selected_rate = zero;
                    for (j, field) in f.hidden_rates[i].iter().enumerate() {
                        if j != i {
                            hidden = hidden.add(rate(field)?)?;
                        }
                    }
                    let fifo = self.law.fifo.as_ref().filter(|params| params.flow == flow);
                    if let Some(params) = fifo {
                        let scale = Interval::point(self.law.intensity_scales.get(i).copied().unwrap_or(1.0));
                        for channel in &params.rates {
                            hidden = hidden.add(rate(channel)?.mul(scale)?)?;
                        }
                    }
                    for mark in &f.observations {
                        let physical = self.law.physical_event(point.state.mode, flow, &mark.label);
                        if fifo.is_some() && physical.is_some_and(|(_, row)| row.sweep.is_some()) {
                            continue;
                        }
                        // Moving price guards may change inside the tube; a
                        // disabled endpoint cannot exclude that physical jump.
                        let variable_guard = physical.is_some_and(|(_, e)| {
                            !e.price_guard.is_empty() || !e.priority_guard.is_empty()
                        });
                        if !variable_guard
                            && !self.model.joint_mark_enabled(
                                self.law,
                                &point,
                                flow,
                                &mark.label,
                            )?
                        {
                            continue;
                        }
                        let sum = if physical.is_some() {
                            &mut hidden
                        } else {
                            &mut receipt
                        };
                        for (j, field) in mark.kernel[i].iter().enumerate() {
                            let mut r = rate(field)?;
                            if variable_guard {
                                r.lower = 0.0;
                            }
                            *sum = sum.add(r)?;
                            if physical.is_none()
                                && let Some(ReceiptWeight::Immediate { label, payload, .. }) =
                                    mark_weight
                                && super::observed_joint_label(&mark.label) == label
                                && super::matches_reset_payload(mark, payload)
                            {
                                selected_rate = selected_rate.add(r)?;
                                if let Some(row) = end_row.as_deref_mut() {
                                    row.add((mark.reset.mode, j), r, self.law.maximum_branches)?;
                                    if r.upper > 0.0 && row.jump_wealth_density.is_some() {
                                        let reward = match mark.wealth[i][j]
                                            .enclose_with_unbounded_axes(tube, &gaussian_axes)
                                        {
                                            Ok(FieldEnclosure::Known(v)) => Some(v),
                                            _ => None,
                                        };
                                        super::projection::add_weighted_moment(
                                            &mut row.jump_wealth_density,
                                            r,
                                            reward,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    for a in self.law.activations_of(point.state.mode) {
                        if point.command_effects[a.command] == super::CommandEffect::NotEffective {
                            hidden = hidden.add(Interval {
                                lower: if a.price_guard.is_empty() {
                                    a.rates_per_theta[i]
                                } else {
                                    0.0
                                },
                                upper: a.rates_per_theta[i],
                            })?;
                        }
                    }
                    let phases = &self.law.delivery.hypotheses[i];
                    for pending in &point.pending {
                        for (j, &r) in phases.transitions[pending.phase].iter().enumerate() {
                            if j != pending.phase {
                                hidden = hidden.add(Interval::point(r))?;
                            }
                        }
                        if !pending.public_received && !pending.public_lost {
                            receipt =
                                receipt.add(Interval::point(phases.public_rates[pending.phase]))?;
                        }
                        receipt =
                            receipt.add(super::private_receipt_rate(self.law, pending, i)?)?;
                    }
                    Ok((hidden, receipt, selected_rate))
                };
                // Survival integrates the whole path. The reset and selected
                // intensity only see endpoints in the receipt's clock interval.
                let panels = if start == end || duration.lower == 0.0 {
                    1
                } else {
                    ((dt / self.propagation.maximum_step).ceil() as usize)
                        .max(2)
                        .min(self.propagation.maximum_steps.max(1))
                };
                let mut hidden_integral = zero;
                let mut receipt_integral = zero;
                let mut left = 0.0;
                let mut previous = start.clone();
                for k in 1..panels {
                    let right = duration.lower * (k as f64 / panels as f64);
                    if right <= left || right >= duration.lower {
                        break;
                    }
                    let next = endpoint(right)?;
                    let (h, r, _) = rates(&hull(&previous, &next), None)?;
                    let width = Interval::point(right).sub(Interval::point(left))?;
                    hidden_integral = hidden_integral.add(h.mul(width)?)?;
                    receipt_integral = receipt_integral.add(r.mul(width)?)?;
                    previous = next;
                    left = right;
                }
                // The last panel includes the entire receive-clock rounding interval.
                let (h, r, _) = rates(&hull(&previous, &end), None)?;
                let remaining = duration.sub(Interval::point(left))?;
                hidden_integral = hidden_integral.add(h.mul(remaining)?)?;
                receipt_integral = receipt_integral.add(r.mul(remaining)?)?;
                let mut selected_rate = if matches!(mark_weight, Some(ReceiptWeight::Immediate { .. })) {
                    let rounded;
                    let receipt_tube = if duration.lower == dt {
                        &end
                    } else if duration.lower == 0.0 {
                        &tube
                    } else {
                        rounded = hull(&endpoint(duration.lower)?, &end);
                        &rounded
                    };
                    rates(receipt_tube, Some(&mut row))?.2
                } else {
                    zero
                };
                let mut quiet = stopped_clock(hidden_integral.add(receipt_integral)?, 1.0)?.0;
                let z = if point.unnotified.is_empty() {
                    one
                } else {
                    survival(Interval::point(
                        self.law.delivery.hypotheses[i].public_rates[0],
                    ))?
                };
                if let Some(ReceiptWeight::Delivery { packet, .. }) = mark_weight {
                    packet.visit_rates(self.law, &point, i, z, |owner, r| {
                        selected_rate = selected_rate.add(r)?;
                        if r.upper > 0.0 {
                            // Only a terminal private receipt can change the
                            // catalog mode. Anonymous PGF roots need not be rebuilt.
                            let mode = match owner {
                                super::delivery_evidence::DeliveryOwner::Private(_, _, true) => {
                                    owner.exact_destination(self.law, &point)?.state.mode
                                }
                                _ => point.state.mode,
                            };
                            row.add((mode, i), r, self.law.maximum_branches)?;
                        }
                        Ok(())
                    })?;
                }
                if !point.unnotified.is_empty() {
                    for cohort in &point.unnotified {
                        let p = Interval::point(cohort.presence());
                        let mut factor = intersect_probability(one.sub(p)?.add(p.mul(z)?)?)?;
                        let mut n = cohort.count;
                        while n != 0 {
                            if n & 1 != 0 {
                                quiet = intersect_probability(quiet.mul(factor)?)?;
                            }
                            n >>= 1;
                            if n > 0 {
                                factor = intersect_probability(factor.mul(factor)?)?;
                            }
                        }
                    }
                }
                let hidden_chance = one.sub(stopped_clock(hidden_integral, 1.0)?.0)?;
                let mass = Interval::point(branch.mass)
                    .div_positive(prior_mass)?
                    .mul(Interval::point(weight).div_positive(theta_sum)?)?;
                let silence = intersect_probability(quiet.add(Interval {
                    lower: 0.0,
                    upper: hidden_chance.upper,
                })?)?;
                // On an uninterrupted path, multiply the *pathwise* survival
                // and intensity envelopes. After a hidden jump only a global
                // intensity cap bounds the unseen receipt density (not 1).
                let (quiet_weight, unresolved) = if let Some(weight) = mark_weight {
                    let chance = Interval {
                        lower: 0.0,
                        upper: hidden_chance.upper,
                    };
                    let tail = match weight {
                        _ if chance.upper == 0.0 => zero,
                        ReceiptWeight::Immediate { label, .. } => {
                            chance.mul(Interval::point(
                                immediate_cap(label)
                                    .ok_or("unbounded marked intensity after hidden jump")?,
                            ))?
                        }
                        ReceiptWeight::Delivery { slot_cap, .. } => {
                            // N(t) 1_{hidden} <= N(0) 1_{hidden} + births(t).
                            // The birth compensator is unconditional; multiplying
                            // it by the hidden probability would undercount paths.
                            let n = point
                                .delivery_slot_ceiling()
                                .and_then(|n| u32::try_from(n).ok())
                                .ok_or("initial delivery-slot ceiling not representable")?;
                            let births = match births_per_second() {
                                Some(rate) => rate.mul(duration)?,
                                None => slot_growth
                                    .get_or_init(|| {
                                        super::slot_growth::SlotGrowth::for_flow(
                                            self,
                                            flow,
                                            held_modes().as_ref().map_err(Clone::clone)?,
                                        )
                                    })
                                    .as_ref()
                                    .map_err(Clone::clone)?
                                    .births(&point, duration)?,
                            };
                            chance
                                .mul(Interval::point(f64::from(n)))?
                                .add(Interval {
                                    lower: 0.0,
                                    upper: births.upper,
                                })?
                                .mul(Interval::point(slot_cap))?
                        }
                    };
                    (quiet.mul(selected_rate)?, tail)
                } else {
                    (
                        quiet,
                        Interval {
                            lower: 0.0,
                            upper: hidden_chance.upper,
                        },
                    )
                };
                let evidence = if mark_weight.is_some() {
                    quiet_weight.add(unresolved)?
                } else {
                    silence
                };
                let packet_mass = mass.mul(evidence)?;
                silence_sum = silence_sum.add(packet_mass)?;
                if let Some((weight, destination)) = marked.as_mut() {
                    use super::projection::add_weighted_moment;
                    // All terms here are relative to this source branch/theta.
                    // Only a pathwise historical anchor survives conditioning.
                    let anchor = (!point.wealth_is_mean).then_some(point.accrued_wealth_bounds);
                    add_weighted_moment(&mut destination.pre_wealth, packet_mass, anchor);
                    if hidden_chance.upper == 0.0 {
                        let running = match f.wealth_rate[i]
                            .enclose_with_unbounded_axes(&tube, &gaussian_axes)
                        {
                            Ok(FieldEnclosure::Known(v)) => v.mul(duration).ok(),
                            _ => None,
                        };
                        let w = packet_mass;
                        add_weighted_moment(
                            &mut destination.activity,
                            w,
                            running.map(|v| Interval::point(v.lower.abs().max(v.upper.abs()))),
                        );
                        add_weighted_moment(&mut destination.pre_wealth, w, running);
                        if let Some(mark) = self.mark_wealth {
                            let axis = mark.mark_axis;
                            let inventory = point.inventory_lots(self.law)?;
                            let move_wealth = || -> Option<Interval> {
                                if inventory == 0 || dt == 0.0 {
                                    return Some(zero);
                                }
                                if gaussian_axes.contains(&axis) || tube[axis].lower <= 0.0 {
                                    return None;
                                }
                                let lo = axis_endpoint(axis, duration.lower).ok()?;
                                let hi = end[axis];
                                Interval {
                                    lower: lo.lower.min(hi.lower),
                                    upper: lo.upper.max(hi.upper),
                                }
                                .sub(start[axis])
                                .ok()?
                                .mul(crate::risk::integer_interval(inventory.into()))
                                .ok()?
                                .mul(Interval::point(mark.tick_lot_value))
                                .ok()
                            };
                            let full = move_wealth();
                            add_weighted_moment(&mut destination.full_mark, w, full);
                            if full.is_some() || w.upper == 0.0 {
                                add_weighted_moment(&mut destination.stopped_mark, w, full);
                            } else {
                                let stopped = mark_gain::Rates::local(
                                    f,
                                    mark,
                                    inventory,
                                    &tube,
                                    &gaussian_axes,
                                )
                                .and_then(|r| r.weighted(dt, quiet_weight, evidence));
                                add_weighted_moment(&mut destination.stopped_mark, mass, stopped);
                            }
                        }
                    } else if packet_mass.upper > 0.0 {
                        let (regular, amount) = *tail_activity.get_or_init(|| {
                            let Ok(modes) = held_modes() else {
                                return (false, None);
                            };
                            let regular = self
                                .nonexplosive_held_flow(Some(prior), modes, flow)
                                .unwrap_or(false);
                            let amount = if regular {
                                self.abs_reward_rate_on(flow, false, modes.iter().copied())
                                    .and_then(|rate| rate.mul(duration).ok())
                            } else {
                                None
                            };
                            (regular, amount)
                        });
                        let cap = (|| {
                            Some(match weight {
                                ReceiptWeight::Immediate { label, .. } => {
                                    Interval::point(immediate_cap(*label)?)
                                }
                                ReceiptWeight::Delivery { slot_cap, .. } => {
                                    if births_per_second().as_ref()?.upper != 0.0 {
                                        return None;
                                    }
                                    crate::risk::integer_interval(
                                        i128::try_from(point.delivery_slot_ceiling()?).ok()?,
                                    )
                                    .mul(Interval::point(*slot_cap))
                                    .ok()?
                                }
                            })
                        })();
                        let burst = || *max_slot_burst.get_or_init(|| {
                            self.delivery_slot_burst_on(
                                flow,
                                held_modes().as_ref().ok()?.iter().copied(),
                            )
                        });
                        let activity = amount.and_then(|v| {
                            if v.upper == 0.0 {
                                Some(zero)
                            } else if cap.is_none() && let ReceiptWeight::Delivery { slot_cap, .. } = weight {
                                // A = accumulated absolute cash variation; J = slot births.
                                // With compensator caps R, B and jump size <= k for J,
                                // d(JA) = J_- dA + A_- dJ + d[J,A] gives
                                // E[JA] <= BR t^2 + k R t. No independent-fill assumption.
                                let births = (*births_per_second())?
                                    .mul(duration).ok()?;
                                let initial = crate::risk::integer_interval(point.delivery_slot_ceiling()? as i128);
                                let k = crate::risk::integer_interval(burst()? as i128);
                                initial.add(k).ok()?.add(births).ok()?.mul(v).ok()?
                                    .mul(Interval::point(*slot_cap)).ok()
                            } else {
                                v.mul(cap?).ok()
                            }
                        });
                        add_weighted_moment(&mut destination.activity, mass, activity);
                        // The compensator covers the whole stopped leg; do NOT
                        // multiply it by the chance of a hidden jump again.
                        let whole = self.mark_wealth.is_none()
                            || held_modes().as_ref().is_ok_and(|modes| {
                                modes.iter().all(|&mode| {
                                    self.law.catalog
                                        .get(mode)
                                        .is_some_and(|mode| mode.inventory_lots == 0)
                                })
                            });
                        add_weighted_moment(
                            &mut destination.pre_wealth,
                            mass,
                            activity.map(|v| Interval {
                                lower: -v.upper,
                                upper: v.upper,
                            }),
                        );
                        if !whole {
                            destination.full_mark = None;
                            let stopped = (|| {
                                regular.then_some(())?;
                                let mark = self.mark_wealth?;
                                let rates = (*tail_mark.get_or_init(|| {
                                    mark_gain::Rates::on_modes(
                                        self,
                                        flow,
                                        mark,
                                        held_modes().as_ref().ok()?.iter().copied(),
                                    )
                                }))?;
                                if cap.is_none() && let ReceiptWeight::Delivery { slot_cap, .. } = weight {
                                    return rates.weighted_delivery(dt, point.delivery_slot_ceiling()?, burst()?,
                                        (*births_per_second())?,
                                        *slot_cap, evidence);
                                }
                                rates.weighted(
                                    dt,
                                    Interval {
                                        lower: 0.0,
                                        upper: cap?.upper,
                                    },
                                    evidence,
                                )
                            })();
                            add_weighted_moment(&mut destination.stopped_mark, mass, stopped);
                        }
                    }
                    let scale = mass.mul(quiet)?;
                    super::projection::add_weighted_moment(
                        &mut destination.jump_wealth_density,
                        scale,
                        row.jump_wealth_density,
                    );
                    if unresolved.upper > 0.0 && destination.jump_wealth_density.is_some() {
                        let reward = *unseen_jump.get_or_init(|| match weight {
                            ReceiptWeight::Immediate { label, payload, .. } => {
                                self.packet_jump_on(
                                    flow,
                                    label,
                                    payload,
                                    held_modes().as_ref().ok()?.iter().copied(),
                                )
                            }
                            ReceiptWeight::Delivery { .. } => Some(zero),
                        });
                        super::projection::add_weighted_moment(
                            &mut destination.jump_wealth_density,
                            mass.mul(unresolved)?,
                            reward,
                        );
                    }
                    for (key, rate) in row.cells {
                        destination.add(key, scale.mul(rate)?, self.law.maximum_branches)?;
                    }
                    destination.omit(
                        mass.mul(unresolved)?
                            .add(scale.mul(Interval::point(row.unresolved))?)?,
                    )?;
                }
                let motion = |axis: usize, time: Interval| -> Result<DiffusionMotion> {
                    // The affine path domain has constant additive variances.
                    let mut variance = Interval::point(f.variance[axis].intercept);
                    for factor in &f.factors {
                        let l = Interval::point(factor.loadings[axis]);
                        variance = variance
                            .add(l.mul(l)?.mul(Interval::point(factor.variance.intercept))?)?;
                    }
                    let x = point.state.coordinates[axis];
                    let drift = &f.drift[axis];
                    if let Some(slope) = drift.own_axis_slope(axis).filter(|k| *k < 0.0) {
                        return DiffusionMotion::reverting(
                            x,
                            time,
                            -slope,
                            drift.intercept,
                            variance,
                        );
                    }
                    let shift = match drift.enclose_with_unbounded_axes(&tube, &gaussian_axes)? {
                        FieldEnclosure::Known(d) => d.mul(time)?,
                        FieldEnclosure::Unknown(reason) => {
                            return Err(format!(
                                "first-hit drift not uniformly bounded: {reason:?}"
                            ));
                        }
                    };
                    Ok(DiffusionMotion::Bounded {
                        x,
                        vt: variance.mul(time)?,
                        shift,
                    })
                };
                // quiet_weight bounds survival (and, for a selected packet,
                // its endpoint intensity) pathwise. The common hidden-jump
                // allowance is a mass or a density in the SAME measure.
                let weigh_hit = |free: Interval, conditioned: bool| -> Result<Interval> {
                    let joint = quiet_weight.mul(free)?;
                    let result = Interval {
                        lower: joint.lower,
                        upper: if conditioned { joint.upper } else { free.upper },
                    }
                    .add(unresolved)?;
                    if mark_weight.is_some() {
                        Ok(result)
                    } else {
                        intersect_probability(result)
                    }
                };
                let target = if let Some(PathQuery::Coordinate {
                    barrier,
                    endpoint: band,
                    silent_through_horizon,
                }) = query
                {
                    let (axis, level, upper) = match barrier {
                        CoordinateBarrier::AtLeast { axis, level } => (axis, level, true),
                        CoordinateBarrier::AtMost { axis, level } => (axis, level, false),
                    };
                    let initial_variance =
                        point.covariance.as_ref().map_or(0.0, |c| c.variance(axis));
                    let x = point.state.coordinates[axis];
                    let already =
                        initial_variance == 0.0 && if upper { x >= level } else { x <= level };
                    let free_hit = |time: Interval, band: Option<Interval>| -> Result<Interval> {
                        if time.upper == 0.0 && initial_variance > 0.0 {
                            return gaussian_far_endpoint(
                                x,
                                Interval::point(initial_variance),
                                level,
                                upper,
                                band,
                            );
                        }
                        if gaussian_axes.contains(&axis) {
                            return motion(axis, time)?.hit(level, upper, band, initial_variance);
                        }
                        // On a monotone uninterrupted path starting on the near
                        // side, crossing and ending in B is exactly ending in
                        // B intersect the far half-line, including equality.
                        let a = axis_endpoint(axis, time.lower)?;
                        let b = if time.upper == time.lower {
                            a
                        } else {
                            axis_endpoint(axis, time.upper)?
                        };
                        let lo = a.lower.min(b.lower);
                        let hi = a.upper.max(b.upper);
                        let mut left = band.map_or(f64::NEG_INFINITY, |v| v.lower);
                        let mut right = band.map_or(f64::INFINITY, |v| v.upper);
                        if !already {
                            if upper {
                                left = left.max(level);
                            } else {
                                right = right.min(level);
                            }
                        }
                        Ok(Interval {
                            lower: f64::from(left <= lo && hi <= right),
                            upper: f64::from(left.max(lo) <= right.min(hi)),
                        })
                    };
                    for (cut, joint_density) in earlier.iter_mut() {
                        // Stop the crossing query at cut, but kill paths and
                        // apply the selected intensity at the actual receipt.
                        let weighted = if already {
                            evidence
                        } else if *cut == 0.0 && initial_variance == 0.0 {
                            zero
                        } else {
                            let free = free_hit(Interval::point(*cut), None)?;
                            quiet_weight.mul(free)?.add(unresolved)?
                        };
                        *joint_density = joint_density.add(mass.mul(weighted)?)?;
                    }
                    if already && band.is_none() {
                        if silent_through_horizon {
                            evidence
                        } else {
                            one
                        }
                    } else {
                        let free = free_hit(duration, band)?;
                        weigh_hit(free, silent_through_horizon)?
                    }
                } else if let Some(PathQuery::AccountLimits {
                    include_financial,
                    silent_through_horizon,
                }) = query
                {
                    let contract = self
                        .law
                        .path_risk
                        .as_ref()
                        .ok_or("missing mandate for inventory first-hit")?;
                    let resources = point
                        .path_risk
                        .as_ref()
                        .ok_or("missing inventory first-hit resources")?;
                    if resources.at_seconds != prior.time
                        || resources.quantity_atoms
                            != point.physical_quantity(self.law)?
                    {
                        return Err("inventory first-hit physical anchor mismatch".into());
                    }
                    let initial_inventory =
                        resources.inventory_breach_without_jump(contract, 0.0)?;
                    if initial_inventory.0
                        || include_financial
                            && self.financial_breach_without_jump(&point, f, i, 0.0)?.0
                    {
                        for (_, density) in earlier.iter_mut() {
                            *density = density.add(mass.mul(evidence)?)?;
                        }
                        if silent_through_horizon {
                            evidence
                        } else {
                            one
                        }
                    } else {
                        // Hitting by time t is increasing in t, though the
                        // instantaneous wealth or margin need not be monotone.
                        let free_at = |time: f64| -> Result<Interval> {
                            let (inv_lo, inv_hi) =
                                resources.inventory_breach_without_jump(contract, time)?;
                            if !include_financial || inv_lo {
                                return Ok(Interval {
                                    lower: f64::from(inv_lo),
                                    upper: f64::from(inv_hi),
                                });
                            }
                            let financial = if let Some(mark) = self
                                .mark_wealth
                                .filter(|m| time > 0.0 && gaussian_axes.contains(&m.mark_axis))
                            {
                                let path = motion(mark.mark_axis, Interval::point(time))?;
                                self.diffusive_financial_breach(&point, f, i, |y, upper| {
                                    path.hit(y, upper, None, 0.0)
                                })?
                            } else {
                                let (a, b) =
                                    self.financial_breach_without_jump(&point, f, i, time)?;
                                Interval {
                                    lower: f64::from(a),
                                    upper: f64::from(b),
                                }
                            };
                            Ok(Interval {
                                lower: financial.lower,
                                upper: if inv_hi { 1.0 } else { financial.upper },
                            })
                        };
                        for (cut, density) in earlier.iter_mut() {
                            let free = free_at(*cut)?;
                            let weighted = if *cut == 0.0 {
                                evidence.mul(free)?
                            } else {
                                weigh_hit(free, true)?
                            };
                            *density = density.add(mass.mul(weighted)?)?;
                        }
                        let mut free = free_at(duration.upper)?;
                        if duration.lower < duration.upper {
                            free.lower = free_at(duration.lower)?.lower;
                        }
                        free.validate()?;
                        weigh_hit(free, silent_through_horizon)?
                    }
                } else {
                    continue;
                };
                mixture = mixture.add(mass.mul(target)?)?;
            }
        }
        if mark_weight.is_some() {
            // Remove only negative rounding endpoints of nonnegative densities.
            mixture.lower = mixture.lower.max(0.0);
            silence_sum.lower = silence_sum.lower.max(0.0);
            return Ok((mixture, silence_sum));
        }
        let silence = intersect_probability(silence_sum)?;
        Ok((
            if query.is_some() {
                intersect_probability(mixture)?
            } else {
                silence
            },
            silence,
        ))
    }

    /// Certify the existing production row only when its entire stopped law
    /// agrees with the analytic law. Positive-rate rows have continuously
    /// distributed receipt times; exact mark mass or cash alone cannot bound
    /// the continuation at the mesh's representative time for every policy.
    pub(super) fn stationary_wait_local_error(
        &self,
        state: &JointPosterior,
        flow: &str,
        duration: f64,
        outcomes: &[SparseOutcome<JointPosterior>],
    ) -> Result<Option<f64>> {
        let [outcome] = outcomes else {
            return Ok(None);
        };
        if outcome.probability != 1.0 || outcome.duration != duration {
            return Ok(None);
        }
        let Some(mut timer) = self.deterministic_timer(state, flow, duration)? else {
            return Ok(None);
        };
        if timer.reward != Interval::point(outcome.reward) {
            return Ok(None);
        }
        let Some(wealth) = exact_sum(timer.endpoint.branches[0].accrued_wealth, outcome.reward)
        else {
            return Ok(None);
        };
        timer.endpoint.branches[0].add_accrued_wealth(outcome.reward)?;
        if timer.endpoint.branches[0].accrued_wealth != wealth {
            return Ok(None);
        }
        // Match the entire successor (clock, physical coordinates, posterior,
        // and cash), not just its projection. This is valid for arbitrary
        // continuations, without a continuity or Lipschitz assumption on V.
        let encode = |state: &JointPosterior| serde_json::to_vec(state).map_err(|e| e.to_string());
        Ok((encode(&timer.endpoint)? == encode(&outcome.state)?).then_some(0.0))
    }

    /// Resting orders and inventory are constant if every transition rate vanishes.
    /// The physical path stays fixed except on explicit unit-speed clocks.
    /// Check zero hazards over the whole swept box, not just the timer or
    /// the observed mesh row: either can miss an earlier physical event.
    fn deterministic_timer(
        &self,
        state: &JointPosterior,
        flow: &str,
        duration: f64,
    ) -> Result<Option<DeterministicTimer>> {
        if state.branches.len() != 1 {
            return Ok(None);
        }
        let (Some(branch), Some(mode)) = (
            state.branches.first(),
            self.law.catalog.get(state.known_mode),
        ) else {
            return Ok(None);
        };
        if !duration.is_finite()
            || duration <= 0.0
            || self.law.path_risk.is_some()
            || !self.model.risk_budgets.is_empty()
            || !mode.commands.is_empty()
            || !mode
                .sides
                .iter()
                .all(|(_, side)| matches!(side, SideState::Empty | SideState::Order { pending: OrderPending::Resting, .. }))
            || !state.known_commands.is_empty()
            || !state.terminal_claims.is_empty()
            || branch.covariance.is_some()
            || !branch.unnotified.is_empty()
            || branch.mass != 1.0
            || !branch.pending.is_empty()
            || branch.state.mode != state.known_mode
            || branch.state.coordinates != state.known_coordinates
            || branch.order_keys != state.known_order_keys
            || !branch.commands.is_empty()
            || !branch.command_effects.is_empty()
        {
            return Ok(None);
        }
        let Some(end) = exact_sum(state.time, duration) else {
            return Ok(None);
        };
        // The production continuous step evaluates fields on delta-theta
        // atoms, including their diagnostic simplex prefix. Certify only a
        // canonical point theta, not a mixture at its averaged prefix.
        let mut support = branch
            .theta
            .masses
            .iter()
            .enumerate()
            .filter(|(_, m)| m.to_bits() != 0);
        let Some((hidden, &theta_mass)) = support.next() else {
            return Ok(None);
        };
        if theta_mass != 1.0 || support.next().is_some() {
            return Ok(None);
        }
        self.law.validate(self.model)?;
        self.model.validate_joint(self.law, state)?;
        self.observation.axes(self.model, state)?;
        let f = self.model.joint_flow(&branch.state, flow)?;
        if f.scheduled.is_some() {
            return Ok(None);
        }
        let clocks = &self.observation.clock_axes;
        let mut tube: Vec<_> = branch
            .state
            .coordinates
            .iter()
            .copied()
            .map(Interval::point)
            .collect();
        for &axis in clocks {
            let Some(next) = exact_sum(branch.state.coordinates[axis], duration) else {
                return Ok(None);
            };
            tube[axis].upper = next;
        }
        // Affine drift is Lipschitz, so checking it along this candidate
        // path identifies the unique ODE solution. Require structural zero
        // diffusion (not just zero volatility at a point).
        let dim = tube.len();
        let constant = |field: &Affine, value| {
            field.intercept == value
                && field.coefficients.len() == dim
                && field.coefficients.iter().all(|c| *c == 0.0)
                && field.nonlinear.is_empty()
        };
        if f.drift.len() != dim
            || f.variance.len() != dim
            || f.variance.iter().any(|v| !constant(v, 0.0))
            || f.factors.iter().any(|factor| {
                let variance = &factor.variance;
                factor.loadings.len() != dim
                    || factor.loadings.iter().any(|v| !v.is_finite())
                    || !(constant(variance, 0.0)
                        || (factor.loadings.iter().all(|v| *v == 0.0)
                            && variance.intercept.is_finite()
                            && variance.intercept >= 0.0
                            && constant(variance, variance.intercept)))
            })
        {
            return Ok(None);
        }
        for (axis, drift) in f.drift.iter().enumerate() {
            let follows_path = if clocks.contains(&axis) {
                // Same contract as advance_known_clocks.
                constant(drift, 1.0)
            } else {
                drift.nonlinear.is_empty() && point_field(drift, &tube)? == Some(0.0)
            };
            if !follows_path {
                return Ok(None);
            }
        }
        if let Some(mark) = self.mark_wealth {
            mark.validate(self.model)?;
            if tube[mark.mark_axis].lower <= 0.0 {
                return Ok(None);
            }
            // With inventory, a changing mark contributes to wealth even on a silent path.
            if mode.inventory_lots != 0 && tube[mark.mark_axis].lower != tube[mark.mark_axis].upper {
                return Ok(None);
            }
        }
        // Empty commands/pending remove activation and delivery hazards.
        // Zero off-diagonal theta rates keep the point atom fixed; diagonal
        // hidden rates are not transitions in the joint kernel.
        let Some(hidden_row) = f.hidden_rates.get(hidden) else {
            return Err("missing joint hidden rate row".into());
        };
        if hidden_row.len() != self.model.hidden_states {
            return Err("invalid joint hidden rate row".into());
        }
        for (j, field) in hidden_row.iter().enumerate() {
            if hidden != j && point_field(field, &tube)? != Some(0.0) {
                return Ok(None);
            }
        }
        for mark in &f.observations {
            // A disabled mark can be excluded at a fixed source. With moving
            // clocks do not extrapolate the guard's value at t=0.
            if clocks.is_empty()
                && !self
                    .model
                    .joint_mark_enabled(self.law, branch, flow, &mark.label)?
            {
                continue;
            }
            let Some(row) = mark.kernel.get(hidden) else {
                return Err("missing joint mark rate row".into());
            };
            if row.len() != self.model.hidden_states {
                return Err("invalid joint mark rate row".into());
            }
            for field in row {
                if point_field(field, &tube)? != Some(0.0) {
                    return Ok(None);
                }
            }
        }
        let Some(wealth_rate) = f.wealth_rate.get(hidden) else {
            return Err("missing joint running wealth rate".into());
        };
        let Some(running) = point_field(wealth_rate, &tube)? else {
            return Ok(None);
        };
        let Some(cash) = super::gaussian::exact_product(duration, running) else {
            return Ok(None);
        };
        let reward = Interval::point(cash);
        let mut endpoint = state.clone();
        endpoint.time = end;
        for &axis in clocks {
            endpoint.known_coordinates[axis] = tube[axis].upper;
            endpoint.branches[0].state.coordinates[axis] = tube[axis].upper;
        }
        self.refresh_known_quote_edges(&mut endpoint)?;
        if endpoint.known_coordinates != endpoint.branches[0].state.coordinates {
            return Ok(None);
        }
        Ok(Some(DeterministicTimer { endpoint, reward }))
    }
}

// Standard normal upper tail. For moderate x integrate the alternating
// expansion of exp(-t²/2) termwise from 0 to x. Consecutive partial sums
// bracket the integral once successive terms decrease. For large x use
// phi(x)*x/(1+x²) <= Q(x) <= phi(x)/x (integration by parts).
fn positive_normal_tail(x: f64) -> Result<Interval> {
    let half = Interval::point(0.5);
    if x == 0.0 {
        return Ok(half);
    }
    // Q(x) <= exp(-x²/2); avoid overflow in x² and preserve a positive upper.
    if x >= 38.0 {
        return Ok(Interval {
            lower: 0.0,
            upper: super::enclosure::exp_endpoint(-700.0)?.upper,
        });
    }
    // Consecutive enclosing binary64 endpoints for 1/sqrt(2*pi).
    let k = Interval {
        lower: 0.3989422804014327_f64.next_down(),
        upper: 0.3989422804014327_f64.next_up(),
    };
    let x = Interval::point(x);
    let xx = x.mul(x)?;
    let z = xx.mul(half)?;
    if x.lower > 3.0 {
        let phi = k.mul(Interval {
            lower: super::enclosure::exp_endpoint(-z.upper)?.lower,
            upper: super::enclosure::exp_endpoint(-z.lower)?.upper,
        })?;
        return intersect_probability(Interval {
            lower: phi
                .mul(x)?
                .div_positive(Interval::point(1.0).add(xx)?)?
                .lower,
            upper: phi.div_positive(x)?.upper,
        });
    }
    let mut term = x;
    let mut sum = x;
    for n in 1..=32 {
        term = term
            .mul(z)?
            .mul(Interval::point((2 * n - 1) as f64))?
            .div_positive(Interval::point((n * (2 * n + 1)) as f64))?;
        if n == 32 {
            return intersect_probability(half.sub(k.mul(Interval {
                lower: sum.lower,
                upper: sum.add(term)?.upper,
            })?)?);
        }
        sum = if n % 2 == 1 {
            sum.sub(term)?
        } else {
            sum.add(term)?
        };
    }
    unreachable!()
}

pub(super) fn normal_tail(z: Interval) -> Result<Interval> {
    fn at(x: f64) -> Result<Interval> {
        if x < 0.0 {
            Interval::point(1.0).sub(positive_normal_tail(-x)?)
        } else {
            positive_normal_tail(x)
        }
    }
    Ok(Interval {
        lower: at(z.upper)?.lower,
        upper: at(z.lower)?.upper,
    })
}

enum DiffusionMotion {
    Bounded {
        x: f64,
        vt: Interval,
        shift: Interval,
    },
    Reverting {
        x: f64,
        vt: Interval,
        k: f64,
        a: f64,
        integral: Interval,
    },
}

impl DiffusionMotion {
    fn reverting(x: f64, time: Interval, k: f64, a: f64, variance: Interval) -> Result<Self> {
        let one = Interval::point(1.0);
        let clock = |t| -> Result<(Interval, Interval)> {
            let (decay, elapsed) = stopped_clock(Interval::point(k), t)?;
            // I = integral exp(ks) ds. No subtraction of near-equal exponentials.
            let integral = elapsed.div_positive(decay)?;
            let vt = variance
                .mul(integral)?
                .mul(Interval::point(0.5))?
                .mul(one.add(one.div_positive(decay)?)?)?;
            Ok((integral, vt))
        };
        let (mut integral, mut vt) = clock(time.upper)?;
        if time.lower != time.upper {
            let (i, v) = clock(time.lower)?;
            integral.lower = i.lower;
            vt.lower = v.lower;
        }
        Ok(Self::Reverting {
            x,
            vt,
            k,
            a,
            integral,
        })
    }

    fn hit(
        &self,
        level: f64,
        upper: bool,
        band: Option<Interval>,
        initial_variance: f64,
    ) -> Result<Interval> {
        match *self {
            Self::Bounded { x, vt, shift } => {
                drift_bounded_hit(x, level, upper, initial_variance, band, vt, shift)
            }
            Self::Reverting {
                x,
                vt,
                k,
                a,
                integral,
            } => {
                // exp(kt) X_t - a I(t) = x + B(vt). For every barrier y,
                // its transformed position y + (ky-a) I(s) is monotone in s.
                let transform = |y: f64| -> Result<Interval> {
                    let y = Interval::point(y);
                    y.add(
                        y.mul(Interval::point(k))?
                            .sub(Interval::point(a))?
                            .mul(integral)?,
                    )
                };
                let end = transform(level)?;
                let levels = Interval {
                    lower: level.min(end.lower),
                    upper: level.max(end.upper),
                };
                let already =
                    initial_variance == 0.0 && if upper { x >= level } else { x <= level };
                reflected_enclosure(
                    x,
                    levels,
                    upper,
                    already,
                    initial_variance,
                    band,
                    vt,
                    transform,
                )
            }
        }
    }
}

/// With constant additive noise, X_s = Y_s + A_s for driftless Y driven by
/// the *same* Brownian path. If drift is uniformly bounded, A_T belongs to
/// `end_shift`, and A_s belongs to its hull with 0 for all s <= T. Translate
/// both the barrier and the endpoint band inwards/outwards. These are event
/// inclusions; no independence of endpoint, drift and crossing is assumed.
fn drift_bounded_hit(
    x: f64,
    level: f64,
    upper: bool,
    initial_variance: f64,
    band: Option<Interval>,
    vt: Interval,
    end_shift: Interval,
) -> Result<Interval> {
    let already = initial_variance == 0.0 && if upper { x >= level } else { x <= level };
    if vt.upper == 0.0 && initial_variance == 0.0 {
        // A deterministic no-jump coordinate still crosses if the final
        // position is on the far side. Keep the band on that same endpoint.
        let end = Interval::point(x).add(end_shift)?;
        let certain = already
            || if upper {
                end.lower >= level
            } else {
                end.upper <= level
            };
        let possible = already
            || if upper {
                x.max(end.upper) >= level
            } else {
                x.min(end.lower) <= level
            };
        return Ok(Interval {
            lower: f64::from(
                certain && band.is_none_or(|b| b.lower <= end.lower && end.upper <= b.upper),
            ),
            upper: f64::from(
                possible && band.is_none_or(|b| b.lower <= end.upper && end.lower <= b.upper),
            ),
        });
    }
    if end_shift == Interval::point(0.0) {
        return segment_hit(x, initial_variance, level, upper, already, band, vt);
    }
    let levels = Interval::point(level).sub(Interval {
        lower: end_shift.lower.min(0.0),
        upper: end_shift.upper.max(0.0),
    })?;
    reflected_enclosure(x, levels, upper, already, initial_variance, band, vt, |y| {
        Interval::point(y).sub(end_shift)
    })
}

fn reflected_enclosure(
    x: f64,
    levels: Interval,
    upper: bool,
    already: bool,
    initial_variance: f64,
    band: Option<Interval>,
    vt: Interval,
    transform_endpoint: impl Fn(f64) -> Result<Interval>,
) -> Result<Interval> {
    let (hard, easy) = if upper {
        (levels.upper, levels.lower)
    } else {
        (levels.lower, levels.upper)
    };
    let hit = |h: f64| already || initial_variance == 0.0 && if upper { x >= h } else { x <= h };
    let (inner, outer) = if let Some(b) = band {
        let l = transform_endpoint(b.lower)?;
        let u = transform_endpoint(b.upper)?;
        (
            Some(Interval {
                lower: l.upper,
                upper: u.lower,
            }),
            Some(Interval {
                lower: l.lower,
                upper: u.upper,
            }),
        )
    } else {
        (None, None)
    };
    let lower = if inner.is_some_and(|b| b.lower > b.upper) {
        0.0
    } else {
        segment_hit(x, initial_variance, hard, upper, hit(hard), inner, vt)?.lower
    };
    let upper_bound = segment_hit(x, initial_variance, easy, upper, hit(easy), outer, vt)?.upper;
    intersect_probability(Interval {
        lower,
        upper: upper_bound,
    })
}

/// Gaussian mass on the far side of an oriented barrier, intersected with
/// the optional endpoint band. Used only for nondegenerate marginals.
fn gaussian_far_endpoint(
    mean: f64,
    variance: Interval,
    level: f64,
    upper: bool,
    band: Option<Interval>,
) -> Result<Interval> {
    variance.validate()?;
    if variance.lower <= 0.0 {
        return Err("Gaussian endpoint variance not separated from zero".into());
    }
    let sd = Interval {
        lower: variance.lower.sqrt().next_down(),
        upper: variance.upper.sqrt().next_up(),
    };
    let orient = |x: f64| if upper { x } else { -x };
    let h = orient(level);
    let tail = |y| {
        normal_tail(
            Interval::point(y)
                .sub(Interval::point(orient(mean)))?
                .div_positive(sd)?,
        )
    };
    if let Some(b) = band {
        let (lo, hi) = if upper {
            (b.lower, b.upper)
        } else {
            (-b.upper, -b.lower)
        };
        let lo = lo.max(h);
        if lo >= hi {
            return Ok(Interval::point(0.0));
        }
        intersect_probability(tail(lo)?.sub(tail(hi)?)?)
    } else {
        intersect_probability(tail(h)?)
    }
}

fn segment_hit(
    x: f64,
    initial_variance: f64,
    level: f64,
    upper: bool,
    already: bool,
    band: Option<Interval>,
    vt: Interval,
) -> Result<Interval> {
    if initial_variance == 0.0 {
        return reflected_mass(x, level, upper, already, band, vt);
    }
    let v = Interval::point(initial_variance);
    if vt.upper == 0.0 {
        return gaussian_far_endpoint(x, v, level, upper, band);
    }
    // Embed the initial marginal as x+B(v). The future increments are
    // fresh; a crossing before v must not count as a hit on this segment.
    let total = v.add(vt)?;
    let extended = reflected_mass(
        x,
        level,
        upper,
        if upper { x >= level } else { x <= level },
        band,
        total,
    )?;
    // Any false hit crossed on [0,v] but ended that prefix on the near side.
    // Reflection (or simply the near-side tail if x started beyond the level)
    // gives exactly Q(|level-x|/sqrt(v)) before imposing the endpoint band.
    let false_prefix = gaussian_far_endpoint(x, v, level, x <= level, None)?;
    let endpoint = gaussian_far_endpoint(x, total, level, upper, band)?;
    let mut lower = extended.sub(false_prefix)?.lower.max(endpoint.lower);
    if band.is_none() {
        lower = lower.max(gaussian_far_endpoint(x, v, level, upper, None)?.lower);
    }
    intersect_probability(Interval {
        lower,
        upper: extended.upper,
    })
}

// Reflection maps paths that crossed and ended below the level to paths
// ending above the reflected endpoint. Above the level a crossing is certain.
fn reflected_mass(
    x: f64,
    level: f64,
    upper: bool,
    already: bool,
    band: Option<Interval>,
    vt: Interval,
) -> Result<Interval> {
    let zero = Interval::point(0.0);
    let one = Interval::point(1.0);
    if vt.upper == 0.0 {
        return Ok(
            if already && band.is_none_or(|b| b.lower <= x && x <= b.upper) {
                one
            } else {
                zero
            },
        );
    }
    if vt.lower <= 0.0 {
        return Err("positive barrier variance not numerically separated from zero".into());
    }
    let sd = Interval {
        lower: vt.lower.sqrt().next_down(),
        upper: vt.upper.sqrt().next_up(),
    };
    let orient = |v: f64| if upper { v } else { -v };
    let x = orient(x);
    let h = orient(level);
    let tail = |v: Interval| normal_tail(v.sub(Interval::point(x))?.div_positive(sd)?);
    let Some(b) = band else {
        return if already {
            Ok(one)
        } else {
            intersect_probability(tail(Interval::point(h))?.mul(Interval::point(2.0))?)
        };
    };
    let (l, u) = if upper {
        (b.lower, b.upper)
    } else {
        (-b.upper, -b.lower)
    };
    if l == u {
        return Ok(zero);
    }
    if already {
        return intersect_probability(tail(Interval::point(l))?.sub(tail(Interval::point(u))?)?);
    }
    let mut mass = zero;
    if l < h {
        let reflect = |v: f64| {
            Interval::point(h)
                .sub(Interval::point(v))?
                .add(Interval::point(h))
        };
        mass = tail(reflect(u.min(h))?)?.sub(tail(reflect(l)?)?)?;
    }
    if u > h {
        mass = mass.add(tail(Interval::point(l.max(h)))?.sub(tail(Interval::point(u))?)?)?;
    }
    intersect_probability(mass)
}

fn point_field(field: &Affine, tube: &[Interval]) -> Result<Option<f64>> {
    Ok(match field.enclose(tube)? {
        FieldEnclosure::Known(value) if value.lower.is_finite() && value.lower == value.upper => {
            Some(value.lower)
        }
        _ => None,
    })
}

/// TwoSum: a rounded binary64 sum plus its exact rounding residual. Reject
/// overflow/nonfinite intermediate results as well as any nonzero residual.
pub(super) fn exact_sum(a: f64, b: f64) -> Option<f64> {
    let sum = a + b;
    let b_virtual = sum - a;
    let residual = (a - (sum - b_virtual)) + (b - b_virtual);
    (sum.is_finite() && residual == 0.0).then_some(sum)
}

/// Uses only outward-rounded basic operations, not a platform `exp` or log.
pub(super) fn stopped_clock(mut hazard: Interval, duration: f64) -> Result<(Interval, Interval)> {
    // The hazard is a sum of nonnegative rates. Remove only artificial
    // negative endpoints from outward rounding near the subnormal range.
    hazard.lower = hazard.lower.max(0.0);
    let h = Interval::point(duration);
    let one = Interval::point(1.0);
    if hazard.upper == 0.0 || duration == 0.0 {
        return Ok((one, h));
    }
    let mut z = hazard.mul(h)?;
    z.lower = z.lower.max(0.0);
    if z.upper <= 0.5 {
        // L/h = sum (-z)^k/(k+1)!, with no cancellation of 1-exp(-z).
        return Ok((alternating(z, 0)?, h.mul(alternating(z, 1)?)?));
    }

    // Scale and square for large hazards. No hazard-dependent time mesh or
    // assumption about what happens to rates after the first jump.
    let two = Interval::point(2.0);
    let mut squares = 0;
    while z.upper > 0.5 {
        z = z.div_positive(two)?;
        z.lower = z.lower.max(0.0);
        squares += 1;
    }
    let mut survival = alternating(z, 0)?;
    for _ in 0..squares {
        survival = intersect_probability(survival.mul(survival)?)?;
    }
    // Avoid dividing by a hazard interval containing zero. The bounded interval [0,h]
    // is valid but deliberately not a point estimate or a zero error claim.
    let elapsed = if hazard.lower > 0.0 {
        let t = one.sub(survival)?.div_positive(hazard)?;
        let t = Interval {
            lower: t.lower.max(0.0),
            upper: t.upper.min(duration),
        };
        t.validate()?;
        t
    } else {
        Interval {
            lower: 0.0,
            upper: duration,
        }
    };
    Ok((survival, elapsed))
}

/// At 0 <= z <= 1/2 the terms of both series decrease to zero. The 11th
/// partial sum is a lower bound and the 12th is an upper bound, pointwise;
/// interval evaluation of these two sums also covers uncertainty in z.
fn alternating(z: Interval, denominator_offset: u32) -> Result<Interval> {
    let mut term = Interval::point(1.0);
    let mut sum = term;
    let mut lower = 0.0;
    for k in 1..=12 {
        term = term
            .mul(z)?
            .div_positive(Interval::point(f64::from(k + denominator_offset)))?;
        sum = if k % 2 == 0 {
            sum.add(term)?
        } else {
            sum.sub(term)?
        };
        if k == 11 {
            lower = sum.lower;
        }
    }
    intersect_probability(Interval {
        lower,
        upper: sum.upper,
    })
}

fn intersect_probability(x: Interval) -> Result<Interval> {
    let x = Interval {
        lower: x.lower.max(0.0),
        upper: x.upper.min(1.0),
    };
    x.validate()?;
    Ok(x)
}
