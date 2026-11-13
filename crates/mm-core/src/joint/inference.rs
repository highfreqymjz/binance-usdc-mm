//! Rao-Blackwellized latent-path bridge: cancellation allocations are summed,
//! event times/marks are sampled. A batch contributes ONE joint likelihood.
use super::{
    Budget,
    hawkes::{Memory, Parameters, validate_ensemble},
    latency::{Censor, Hazard, Sample},
    market::{
        Cancellation, LatentEvent, Market, OrderKey, UNKNOWN_DEPTH, leaves_depth_support,
        next_event,
    },
    numeric::{Random, log_add, normalize_log, positive_mass},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use trading_types::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DepthEvidence {
    pub side: i8,
    pub price: i64,
    pub lower: i64,
    pub upper: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradeEvidence {
    pub side: i8,
    pub price: i64,
    pub quantity: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrivateEvidence {
    pub key: OrderKey,
    pub cumulative: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observation {
    pub local_sequence: u64,
    pub received_at: f64,
    /// Interval in the local monotonic clock, including clock-offset uncertainty.
    pub source_lower: f64,
    pub source_upper: f64,
    pub depth: Vec<DepthEvidence>,
    /// Aggregates since this source's previous cursor, NOT latent order counts.
    /// The cursor of a source is replaced by the path's totals after every
    /// batch, so a price key the batch does not list is unconstrained for
    /// that interval: a source that saw no trade at a price must list it
    /// with quantity 0.
    pub trades: Vec<TradeEvidence>,
    pub private: Vec<PrivateEvidence>,
    pub source: String,
    pub latency_features: Vec<f64>,
}
impl Observation {
    pub fn validate(&self, last: f64, sequence: u64) -> Result<()> {
        if self.local_sequence <= sequence
            || self.source.is_empty()
            || !self.received_at.is_finite()
            || self.received_at < last
            || !self.source_lower.is_finite()
            || !self.source_upper.is_finite()
            || self.source_upper < self.source_lower
            || self.source_upper > self.received_at
            || self.depth.iter().any(|d| {
                ![-1, 1].contains(&d.side) || d.price <= 0 || d.lower < 0 || d.upper < d.lower
            })
            || self
                .trades
                .iter()
                .any(|t| ![-1, 1].contains(&t.side) || t.price <= 0 || t.quantity < 0)
            || self.private.iter().any(|p| p.cumulative < 0)
        {
            return Err("invalid causal observation batch".into());
        }
        // Each key is a single aggregate constraint. Repeating a key would
        // silently reinterpret raw prints as independent aggregate evidence.
        let mut depth = BTreeSet::new();
        let mut trades = BTreeSet::new();
        let mut private = BTreeSet::new();
        if self.depth.iter().any(|d| !depth.insert((d.side, d.price)))
            || self
                .trades
                .iter()
                .any(|t| !trades.insert((t.side, t.price)))
            || self.private.iter().any(|p| !private.insert(p.key.clone()))
            || self.latency_features.iter().any(|x| !x.is_finite())
        {
            return Err("duplicate evidence key or invalid delivery condition".into());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub market: Market,
    pub parameter: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hypothesis {
    pub weight: f64,
    pub parameter: usize,
    pub memory: Memory,
    pub market: Market,
    pub origin: f64,
    /// Latent events strictly before `origin` that only set the memory at
    /// `origin` (they are not evidence of this belief). Empty asserts a
    /// process at rest, h(origin) = 0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warmup: Vec<LatentEvent>,
    pub history: Vec<LatentEvent>,
    /// Retained event snapshots allow late evidence to condition present belief
    /// without altering a previously issued decision.
    pub checkpoints: Vec<Checkpoint>,
    pub trade_cursors: BTreeMap<String, BTreeMap<String, i64>>,
    pub source_cursors: BTreeMap<String, f64>,
    /// Own cumulative fill already confirmed by a private report, per order
    /// id (at least `market.initial_cumulative`). Fills beyond it are
    /// unreported on this path and their silence is evidence.
    #[serde(default)]
    pub notified: BTreeMap<u64, i64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HiddenModel {
    pub parameters: Vec<Parameters>,
    pub prior: Vec<f64>,
    pub cancellations: Vec<Cancellation>,
    pub deliveries: Vec<Hazard>,
    /// Delivery-law condition of private execution reports. Reports are
    /// event-triggered, so a path with an own fill that has not been reported
    /// by r is weighted by the report survival S(r - t_fill) of the same
    /// delivery hazard. Required whenever a path carries an own fill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_latency_features: Option<Vec<f64>>,
}
impl HiddenModel {
    pub fn fingerprint(&self) -> Result<String> {
        use sha2::{Digest, Sha256};
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(self).map_err(|e| e.to_string())?)
        ))
    }
    pub fn validate(&self, budget: &Budget) -> Result<()> {
        budget.validate()?;
        let n = self.parameters.len();
        if n == 0 || n > budget.states {
            return Err("hidden state capacity exhausted".into());
        }
        validate_ensemble(&self.parameters, budget.tolerance, budget.iterations)?;
        if self.prior.len() != n
            || self.cancellations.len() != n
            || self.deliveries.len() != n
            || (positive_mass(&self.prior)? - 1.0).abs() > budget.tolerance
        {
            return Err("invalid hidden-state prior".into());
        }
        if self
            .cancellations
            .iter()
            .any(|c| !c.age_coefficient.is_finite() || !c.rank_coefficient.is_finite())
        {
            return Err("invalid cancellation allocation parameters".into());
        }
        for d in &self.deliveries {
            d.validate()?;
            if let Some(features) = &self.private_latency_features {
                d.cumulative(0.0, features)?;
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Diagnostics {
    pub log_evidence: f64,
    pub effective_samples: f64,
    pub resampled_mass: f64,
    pub particles: usize,
    pub maximum_normalized_weight: f64,
    /// This is Monte Carlo degeneracy, not a certificate of model accuracy.
    pub exhausted: bool,
    /// Prior-predictive mass of the paths that left the modelled depth
    /// support during this update (a take beyond the known levels),
    /// epsilon = dropped weight / propagated weight. The posterior is
    /// conditioned on staying in support and `log_evidence` is the
    /// in-support part ln Z_in. Updates with
    /// epsilon > MAXIMUM_UNSUPPORTED_MASS fail closed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unsupported_mass: f64,
    /// R_t: an upper bound on the posterior odds, after this update, that
    /// the latent path left the modelled depth at this or any earlier update
    /// of the belief (`Belief::unsupported_odds`). The prior mass epsilon
    /// alone does not bound the posterior: an observation that is unlikely
    /// in support (small Z_in) can be explained mostly by paths that left,
    /// and a path dropped earlier keeps explaining later batches after its
    /// mass is gone from the particles. With I_t, O_t the joint in- and
    /// out-of-support masses after t batches and R_t >= O_t / I_t,
    ///   R_t = (R_{t-1} L_out,t + sum_dropped w_j L_j,t) / Z_in,t,
    /// where Z_in,t = I_t / I_{t-1} is this update's in-support evidence,
    /// L_j,t bounds the whole remaining likelihood of a path dropped now
    /// (batch t and its private-report refunds), and L_out,t bounds the
    /// batch-t likelihood of any path that already left. Then
    ///   P(out of support | batches 1..t) = O_t / (I_t + O_t) <= R_t / (1 + R_t),
    ///   0 <= ln Z_1..t - ln Z_in,1..t <= ln(1 + R_t)   (`log_evidence_gap_bound`)
    /// for a belief created by `Belief::new` (R_0 = 0); a per-update
    /// rho_t = epsilon_t L_max,t / Z_in,t is not such a bound, and neither
    /// is sum_t ln(1 + rho_t).
    ///
    /// L_j,t is evaluated per dropped path from what is known at the cut:
    /// the depth, trade and private-cumulative indicators are bounded by 1,
    /// the delivery density and timestamp width are those of its own source
    /// draw, and every private-report factor from the cut on is bounded by
    /// the refunds exp(H(previous - t_f)) of its unconfirmed fills before the
    /// previous batch (`report_refund_bound`). L_out,t takes the indicators
    /// and private factors as 1 and the largest delivery likelihood of the
    /// batch's timestamp interval over all delivery laws. Updates with
    /// R_t > MAXIMUM_UNSUPPORTED_EVIDENCE_RATIO fail closed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unsupported_evidence_ratio: f64,
    /// ln(1 + R_t): the in-support log evidence of all batches so far is low
    /// by at most this (cumulative, not per update).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub log_evidence_gap_bound: f64,
}
fn is_zero(x: &f64) -> bool {
    *x == 0.0
}
/// Largest per-update prior-predictive mass allowed to leave the modelled
/// depth support before a belief update fails closed (support error budget,
/// as the CTMC `unsupported_mass`).
pub const MAXIMUM_UNSUPPORTED_MASS: f64 = 0.01;
/// Largest carried out-of-support odds R_t
/// (`Diagnostics::unsupported_evidence_ratio`, `Belief::unsupported_odds`)
/// accepted by a belief update: the posterior out-of-support probability is
/// then at most R / (1 + R) < 0.01 and the in-support log evidence of all
/// batches so far is low by at most ln(1.01) = 0.00995 nats.
pub const MAXIMUM_UNSUPPORTED_EVIDENCE_RATIO: f64 = 0.01;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Belief {
    pub kernel_sha256: String,
    pub hypotheses: Vec<Hypothesis>,
    pub available_at: f64,
    pub local_sequence: u64,
    pub diagnostics: Diagnostics,
    /// R: upper bound on the posterior odds that the latent path has left
    /// the modelled depth at some update so far, relative to the in-support
    /// posterior held in `hypotheses` (see
    /// `Diagnostics::unsupported_evidence_ratio`). 0 for a new belief; it is
    /// carried across updates because a dropped path keeps explaining later
    /// batches. Required in the serialized belief: a belief stored before
    /// this field existed has unknown odds and does not load.
    pub unsupported_odds: f64,
}
impl Hypothesis {
    /// Memory at `market.time` under `p`, conditioned on the whole retained
    /// past: h(origin) = sum over warm-up events e of beta_k g(e)
    /// exp(-beta_k (origin - t_e)) (`hawkes::warmed_memory`), then the
    /// retained history is replayed. Used to validate the stored memory and to
    /// re-warm a belief under another kernel.
    pub fn rebuild_memory(&self, p: &Parameters) -> Result<Memory> {
        let warmup: Vec<super::hawkes::ExactEvent> = self
            .warmup
            .iter()
            .map(|e| -> Result<super::hawkes::ExactEvent> {
                if e.channel >= p.channels.len() || e.mark.quantity <= 0 {
                    return Err("invalid warm-up latent event".into());
                }
                Ok(super::hawkes::ExactEvent {
                    time: e.time,
                    channel: e.channel,
                    mark: e.mark.clone(),
                    features_after: Vec::new(),
                    mark_context_after: None,
                })
            })
            .collect::<Result<_>>()?;
        let mut rebuilt = super::hawkes::warmed_memory(p, self.origin, &warmup)?;
        for e in &self.history {
            if !e.time.is_finite()
                || e.time < self.origin
                || e.time > self.market.time
                || e.channel >= p.channels.len()
                || e.mark.quantity <= 0
            {
                return Err("invalid retained latent history".into());
            }
            rebuilt.advance(p, e.time)?;
            rebuilt.excite(p, e.channel, &e.mark)?;
        }
        rebuilt.advance(p, self.market.time)?;
        Ok(rebuilt)
    }
    pub fn validate(&self, model: &HiddenModel, budget: &Budget) -> Result<()> {
        let p = model
            .parameters
            .get(self.parameter)
            .ok_or("posterior parameter version mismatch")?;
        self.market.validate()?;
        self.memory.validate(p)?;
        if !self.weight.is_finite()
            || self.weight < 0.0
            || !self.origin.is_finite()
            || self.origin > self.market.time
            || self.memory.time != self.market.time
            || self.history.len() > budget.events
            || self.checkpoints.is_empty()
            || self.checkpoints.len() > budget.events.saturating_mul(2).saturating_add(1)
            || self.checkpoints[0].market.time != self.origin
            || self.history.windows(2).any(|w| w[0].time > w[1].time)
            || self
                .checkpoints
                .windows(2)
                .any(|w| w[0].market.time > w[1].market.time)
        {
            return Err("invalid posterior history or clocks".into());
        }
        let rebuilt = self.rebuild_memory(p)?;
        if rebuilt
            .h
            .iter()
            .flatten()
            .zip(self.memory.h.iter().flatten())
            .any(|(a, b)| (a - b).abs() > budget.tolerance * (1.0 + a.abs()))
        {
            return Err("posterior memory was not warmed under this kernel".into());
        }
        for c in &self.checkpoints {
            c.market.validate()?;
            if c.parameter >= model.parameters.len() || c.market.time > self.market.time {
                return Err("invalid delayed source checkpoint".into());
            }
        }
        if self.source_cursors.iter().any(|(k, t)| {
            k.is_empty() || !t.is_finite() || *t < self.origin || *t > self.market.time
        }) || self
            .trade_cursors
            .iter()
            .any(|(k, c)| k.is_empty() || c.values().any(|q| *q < 0))
            || self.notified.values().any(|q| *q < 0)
        {
            return Err("invalid observation cursors".into());
        }
        Ok(())
    }
}
impl Belief {
    pub fn validate(&self, model: &HiddenModel, budget: &Budget) -> Result<()> {
        model.validate(budget)?;
        if self.kernel_sha256 != model.fingerprint()?
            || !self.available_at.is_finite()
            || self.hypotheses.len() > budget.states
            || !self.unsupported_odds.is_finite()
            || self.unsupported_odds < 0.0
            || self.unsupported_odds > MAXIMUM_UNSUPPORTED_EVIDENCE_RATIO
            || (positive_mass(&self.hypotheses.iter().map(|h| h.weight).collect::<Vec<_>>())? - 1.0)
                .abs()
                > budget.tolerance
        {
            return Err("invalid posterior mass, capacity or kernel version".into());
        }
        for h in &self.hypotheses {
            h.validate(model, budget)?;
            if h.market.time != self.available_at {
                return Err("posterior availability mismatch".into());
            }
        }
        Ok(())
    }

    /// A belief whose memory starts at rest, h(origin) = 0. When the process
    /// ran before `market.time` this omits the inherited excitation (about
    /// n Lambda / beta expected events); use `with_warmup` when the preceding
    /// latent events are known.
    pub fn new(model: &HiddenModel, market: Market, budget: &Budget) -> Result<Self> {
        Self::with_warmup(model, market, &[], budget)
    }
    /// A belief conditioned on the latent events before `market.time`:
    /// every hypothesis starts from h(origin) computed from `warmup` under
    /// its own kernel, and the warm-up is retained so validation and
    /// re-warming under another kernel recompute the same conditioning.
    pub fn with_warmup(
        model: &HiddenModel,
        mut market: Market,
        warmup: &[LatentEvent],
        budget: &Budget,
    ) -> Result<Self> {
        model.validate(budget)?;
        if warmup.len() > budget.events {
            return Err("warm-up history capacity exhausted".into());
        }
        market.validate()?;
        let known: Vec<_> = market
            .bids
            .values()
            .chain(market.asks.values())
            .flat_map(|l| &l.segments)
            .filter_map(|s| {
                if let super::market::Owner::Own(k) = &s.owner {
                    Some(k.clone())
                } else {
                    None
                }
            })
            .collect();
        market.known_orders.extend(known);
        let time = market.time;
        let mut hypotheses = Vec::new();
        for (i, p) in model.prior.iter().enumerate() {
            if *p > 0.0 {
                let mut h = Hypothesis {
                    weight: *p,
                    parameter: i,
                    memory: Memory::empty(&model.parameters[i], time)?,
                    market: market.clone(),
                    origin: time,
                    warmup: warmup.to_vec(),
                    history: vec![],
                    checkpoints: vec![Checkpoint {
                        market: market.clone(),
                        parameter: i,
                    }],
                    trade_cursors: BTreeMap::new(),
                    source_cursors: BTreeMap::new(),
                    notified: BTreeMap::new(),
                };
                h.memory = h.rebuild_memory(&model.parameters[i])?;
                hypotheses.push(h);
            }
        }
        Ok(Self {
            kernel_sha256: model.fingerprint()?,
            hypotheses,
            available_at: time,
            local_sequence: 0,
            diagnostics: Diagnostics::default(),
            unsupported_odds: 0.0,
        })
    }
    /// Atomic update: failure retains the old posterior. `paths` is a numerical
    /// budget, not a permanently fixed queue/run-length support.
    pub fn update(
        &mut self,
        model: &HiddenModel,
        observation: &Observation,
        paths: usize,
        rng: &mut Random,
        budget: &Budget,
    ) -> Result<Diagnostics> {
        observation.validate(self.available_at, self.local_sequence)?;
        self.validate(model, budget)?;
        let mut trial_rng = rng.clone();
        let rng_trial = &mut trial_rng;
        if paths == 0 || paths > budget.states {
            return Err("invalid bridge path budget".into());
        }
        let mut branches = self.hypotheses.clone();
        let mut resampled_mass = 0.0;
        // Particle allocation samples joint (r,z,theta), preserving correlations.
        branches = resample(&branches, paths, rng_trial)?;
        let propagated: f64 = branches.iter().map(|h| h.weight).sum();
        let (mut particles, dropped) = propagate_split(
            branches,
            model,
            observation.received_at,
            rng_trial,
            budget,
            &mut resampled_mass,
        )?;
        let unsupported: f64 = dropped.iter().map(|h| h.weight).sum();
        let unsupported_mass = unsupported / propagated;
        if !unsupported_mass.is_finite() || unsupported_mass > MAXIMUM_UNSUPPORTED_MASS {
            return Err(
                "belief mass leaving the modelled depth exceeds the unsupported budget: expand support"
                    .into(),
            );
        }
        let mut logs = Vec::with_capacity(particles.len());
        for h in &mut particles {
            let lower = observation.source_lower.max(h.origin);
            if observation.source_upper < lower {
                logs.push(f64::NEG_INFINITY);
                continue;
            }
            let width = observation.source_upper - lower;
            let source = if width == 0.0 {
                lower
            } else {
                lower + rng_trial.uniform() * width
            };
            if h.source_cursors
                .get(&observation.source)
                .is_some_and(|t| source < *t)
            {
                logs.push(f64::NEG_INFINITY);
                continue;
            }
            let at = h
                .checkpoints
                .iter()
                .rev()
                .find(|p| p.market.time <= source)
                .ok_or("observation predates retained bridge history")?;
            let ll = joint_observation(
                &at.market,
                h.trade_cursors.get(&observation.source),
                observation,
            )?;
            let delay = observation.received_at - source;
            let delivery = model.deliveries[at.parameter].log_likelihood(&Sample {
                features: observation.latency_features.clone(),
                censor: Censor::Exact(delay),
                entry: 0.0,
                weight: 1.0,
            })?;
            // Uniform proposal over the timestamp interval: account for its density.
            let at_trades = at.market.trades.clone();
            let silence = if ll.is_finite() {
                report_silence(model, h, observation, self.available_at)?
            } else {
                0.0
            };
            logs.push(
                h.weight.ln()
                    + ll
                    + delivery
                    + silence
                    + if width > 0.0 { width.ln() } else { 0.0 },
            );
            h.trade_cursors
                .insert(observation.source.clone(), at_trades);
            h.source_cursors.insert(observation.source.clone(), source);
        }
        let (weights, log_evidence) = normalize_log(&logs)?;
        // Out-of-support evidence bound (see
        // `Diagnostics::unsupported_evidence_ratio`), on the same scale as
        // `logs` (weight times likelihood; the in-support posterior has
        // mass 1). Paths that left at earlier updates: R_{t-1} L_out,t.
        let mut log_out = if self.unsupported_odds > 0.0 {
            self.unsupported_odds.ln()
                + departed_likelihood_bound(model, &self.hypotheses, observation)?
        } else {
            f64::NEG_INFINITY
        };
        // Paths dropped by this update: w_j L_j,t.
        for h in &dropped {
            let lower = observation.source_lower.max(h.origin);
            if observation.source_upper < lower {
                continue;
            }
            let width = observation.source_upper - lower;
            let source = if width == 0.0 {
                lower
            } else {
                lower + rng_trial.uniform() * width
            };
            let delivery = model.deliveries[h.parameter].log_likelihood(&Sample {
                features: observation.latency_features.clone(),
                censor: Censor::Exact(observation.received_at - source),
                entry: 0.0,
                weight: 1.0,
            })?;
            let refund = report_refund_bound(model, h, self.available_at)?;
            log_out = log_add(
                log_out,
                h.weight.ln() + delivery + refund + if width > 0.0 { width.ln() } else { 0.0 },
            );
        }
        let unsupported_odds = (log_out - log_evidence).exp();
        if !unsupported_odds.is_finite() || unsupported_odds > MAXIMUM_UNSUPPORTED_EVIDENCE_RATIO {
            return Err(
                "paths leaving the modelled depth may explain too much of this observation (unsupported evidence bound exceeded): expand support"
                    .into(),
            );
        }
        let effective_samples = 1.0 / weights.iter().map(|p| p * p).sum::<f64>();
        let maximum_normalized_weight = weights.iter().copied().fold(0.0, f64::max);
        for (h, w) in particles.iter_mut().zip(weights) {
            h.weight = w;
        }
        particles.retain(|h| h.weight > 0.0);
        let diagnostics = Diagnostics {
            log_evidence,
            effective_samples,
            resampled_mass,
            particles: particles.len(),
            maximum_normalized_weight,
            exhausted: effective_samples < 2.0,
            unsupported_mass,
            unsupported_evidence_ratio: unsupported_odds,
            log_evidence_gap_bound: unsupported_odds.ln_1p(),
        };
        *rng = trial_rng;
        self.hypotheses = particles;
        self.available_at = observation.received_at;
        self.local_sequence = observation.local_sequence;
        self.diagnostics = diagnostics.clone();
        self.unsupported_odds = unsupported_odds;
        Ok(diagnostics)
    }
}
/// Log-likelihood of the private-report stream on (previous, r], r = received.
///
/// Reports are event-triggered: a fill at t_f is reported after a delay with
/// cumulative hazard H (the delivery hazard under `private_latency_features`).
/// Per fill the sequential factors are
///   still unreported at r:   S(r - t_f) / S(max(previous, t_f) - t_f)
///                          = exp(-[H(r - t_f) - H(max(previous, t_f) - t_f)]),
///   reported by this batch:  the batch's own delivery density f(r - s) is
///                            already in the weight, and f is the density of
///                            the whole delay from the match, so the silence
///                            accumulated up to `previous` is removed again:
///                            exp(+H(max(previous, t_f) - t_f)).
/// The product telescopes to f(r - t_f) for a reported fill and to
/// S(r - t_f) for a silent one (exact when the batch's source time is the
/// fill time), the belief_qvi pi_j(lambda_bar - lambda_j) silence term.
/// Assumes the private stream is complete and ordered: a fill on this path
/// that no report covers was not reported.
fn report_silence(
    model: &HiddenModel,
    h: &mut Hypothesis,
    o: &Observation,
    previous: f64,
) -> Result<f64> {
    let r = o.received_at;
    let mut ids: BTreeSet<u64> = h.market.fills.iter().map(|f| f.key.id).collect();
    ids.extend(o.private.iter().map(|p| p.key.id));
    let mut log = 0.0;
    for id in ids {
        let confirmed = h
            .notified
            .get(&id)
            .copied()
            .unwrap_or(0)
            .max(h.market.initial_cumulative.get(&id).copied().unwrap_or(0));
        let reported = o
            .private
            .iter()
            .find(|p| p.key.id == id)
            .map_or(confirmed, |p| p.cumulative.max(confirmed));
        let mut fills: Vec<_> = h.market.fills.iter().filter(|f| f.key.id == id).collect();
        fills.sort_by(|a, b| a.time.total_cmp(&b.time));
        let mut cumulative = h.market.initial_cumulative.get(&id).copied().unwrap_or(0);
        for f in fills {
            cumulative = cumulative
                .checked_add(f.quantity)
                .ok_or("cumulative fill overflow")?;
            if cumulative <= confirmed || f.time > r {
                continue;
            }
            let features = model
                .private_latency_features
                .as_ref()
                .ok_or("own fill on a path without a private report delivery law")?;
            let hazard = &model.deliveries[h.parameter];
            let before = hazard.cumulative((previous - f.time).max(0.0), features)?;
            if cumulative <= reported {
                log += before;
            } else {
                log -= hazard.cumulative(r - f.time, features)? - before;
            }
        }
        if reported > confirmed {
            h.notified.insert(id, reported);
        }
    }
    Ok(log)
}
/// Upper bound on the product of all private-report factors of
/// `report_silence`, from this batch on, for a path whose continuation after
/// its cut is unknown. Per fill the factors from the batch after `previous`
/// telescope to S(r_T - t_f) / S(max(previous, t_f) - t_f) while it stays
/// unreported or to 1 / S(max(previous, t_f) - t_f) once a report covers
/// it, both at most exp(H(max(previous, t_f) - t_f)): that refund is
/// nonzero only for a fill before `previous`, which the path already holds,
/// and fills after the cut contribute at most 1. Sums the refunds of every
/// held fill not yet confirmed, whichever batch reports it, so the bound
/// covers this and every later batch of the dropped path.
fn report_refund_bound(model: &HiddenModel, h: &Hypothesis, previous: f64) -> Result<f64> {
    let mut log = 0.0;
    let ids: BTreeSet<u64> = h.market.fills.iter().map(|f| f.key.id).collect();
    for id in ids {
        let confirmed = h
            .notified
            .get(&id)
            .copied()
            .unwrap_or(0)
            .max(h.market.initial_cumulative.get(&id).copied().unwrap_or(0));
        let mut fills: Vec<_> = h.market.fills.iter().filter(|f| f.key.id == id).collect();
        fills.sort_by(|a, b| a.time.total_cmp(&b.time));
        let mut cumulative = h.market.initial_cumulative.get(&id).copied().unwrap_or(0);
        for f in fills {
            cumulative = cumulative
                .checked_add(f.quantity)
                .ok_or("cumulative fill overflow")?;
            if cumulative <= confirmed || f.time >= previous {
                continue;
            }
            let features = model
                .private_latency_features
                .as_ref()
                .ok_or("own fill on a path without a private report delivery law")?;
            log += model.deliveries[h.parameter].cumulative(previous - f.time, features)?;
        }
    }
    Ok(log)
}
/// ln L_out,t: upper bound on the likelihood of batch `o` for a path that
/// left the modelled depth at an earlier update. Its state is unknown, so
/// the depth, trade and private indicators are bounded by 1 and its
/// private-report factors were bounded in full when it was dropped
/// (`report_refund_bound`). What remains is the delivery term of the
/// timestamp interval [lower, upper], lower = max(source_lower, origin):
/// with a point timestamp the density f(r - lower); otherwise the in-support
/// estimate width f(r - s), s uniform, has mean
///   int_lower^upper f(r - s) ds = S(r - upper) - S(r - lower),
/// so that integral is used. The source cursor (s at least the source's
/// previous time) only shrinks the interval and is ignored. Maximized over
/// every delivery law of the model and every origin of the belief.
fn departed_likelihood_bound(
    model: &HiddenModel,
    hypotheses: &[Hypothesis],
    o: &Observation,
) -> Result<f64> {
    let mut origins: Vec<f64> = hypotheses.iter().map(|h| h.origin).collect();
    origins.sort_by(f64::total_cmp);
    origins.dedup();
    let mut bound = f64::NEG_INFINITY;
    for origin in origins {
        let lower = o.source_lower.max(origin);
        if o.source_upper < lower {
            continue;
        }
        let censor = if o.source_upper == lower {
            Censor::Exact(o.received_at - lower)
        } else {
            Censor::Interval {
                lower: o.received_at - o.source_upper,
                upper: o.received_at - lower,
            }
        };
        for d in &model.deliveries {
            bound = bound.max(d.log_likelihood(&Sample {
                features: o.latency_features.clone(),
                censor: censor.clone(),
                entry: 0.0,
                weight: 1.0,
            })?);
        }
    }
    Ok(bound)
}
fn joint_observation(
    market: &Market,
    cursor: Option<&BTreeMap<String, i64>>,
    o: &Observation,
) -> Result<f64> {
    for d in &o.depth {
        let q = market.depth(d.side, d.price)?;
        if q < d.lower || q > d.upper {
            return Ok(f64::NEG_INFINITY);
        }
    }
    for t in &o.trades {
        let key = format!("{}:{}", t.side, t.price);
        let current = market.trades.get(&key).copied().unwrap_or(0);
        let previous = cursor.and_then(|c| c.get(&key)).copied().unwrap_or(0);
        if current
            .checked_sub(previous)
            .ok_or("trade cursor regression")?
            != t.quantity
        {
            return Ok(f64::NEG_INFINITY);
        }
    }
    for p in &o.private {
        if !market.knows(&p.key) {
            return Ok(f64::NEG_INFINITY);
        }
        let cumulative = market.cumulative(p.key.id)?;
        if cumulative != p.cumulative {
            return Ok(f64::NEG_INFINITY);
        }
    }
    Ok(0.0)
}
pub fn resample(
    particles: &[Hypothesis],
    count: usize,
    rng: &mut Random,
) -> Result<Vec<Hypothesis>> {
    if count == 0 {
        return Err("zero resampling budget".into());
    }
    let weights: Vec<f64> = particles.iter().map(|p| p.weight).collect();
    let total = positive_mass(&weights)?;
    let offset = rng.uniform() / count as f64;
    let mut index = 0;
    let mut cumulative = weights[0] / total;
    let mut result = Vec::with_capacity(count);
    for i in 0..count {
        let u = offset + i as f64 / count as f64;
        while cumulative < u && index + 1 < weights.len() {
            index += 1;
            cumulative += weights[index] / total;
        }
        let mut h = particles[index].clone();
        h.weight = total / count as f64;
        result.push(h);
    }
    Ok(result)
}
/// Propagate every path to `end`; a path that leaves the modelled depth
/// support is an error (see `propagate_supported`).
pub fn propagate(
    paths: Vec<Hypothesis>,
    model: &HiddenModel,
    end: f64,
    rng: &mut Random,
    budget: &Budget,
    resampled_mass: &mut f64,
) -> Result<Vec<Hypothesis>> {
    let (out, dropped) = propagate_split(paths, model, end, rng, budget, resampled_mass)?;
    if !dropped.is_empty() {
        return Err(UNKNOWN_DEPTH.into());
    }
    Ok(out)
}
/// As `propagate`, but a path whose next event is a take beyond the
/// modelled depth or one that empties a side (`leaves_depth_support`) is
/// removed and its weight added to
/// `unsupported` instead of failing every path: its continuation is unknown,
/// so it is the explicit out-of-support branch (as the CTMC overflow state),
/// never silently renormalised into the supported paths by the caller.
pub fn propagate_supported(
    paths: Vec<Hypothesis>,
    model: &HiddenModel,
    end: f64,
    rng: &mut Random,
    budget: &Budget,
    resampled_mass: &mut f64,
    unsupported: &mut f64,
) -> Result<Vec<Hypothesis>> {
    let (out, dropped) = propagate_split(paths, model, end, rng, budget, resampled_mass)?;
    *unsupported += dropped.iter().map(|h| h.weight).sum::<f64>();
    Ok(out)
}
/// As `propagate_supported`, returning the dropped paths themselves (in
/// their state at the cut) so the caller can bound their evidence.
fn propagate_split(
    mut paths: Vec<Hypothesis>,
    model: &HiddenModel,
    end: f64,
    rng: &mut Random,
    budget: &Budget,
    resampled_mass: &mut f64,
) -> Result<(Vec<Hypothesis>, Vec<Hypothesis>)> {
    let mut dropped = Vec::new();
    model.validate(budget)?;
    for h in &paths {
        h.validate(model, budget)?;
    }
    for _ in 0..budget.events {
        let mut next = Vec::new();
        let mut complete = true;
        for mut h in paths {
            if h.market.time >= end {
                next.push(h);
                continue;
            }
            if let Some(e) = advance_kernel(model, &mut h, end, rng, budget)? {
                let p = &model.parameters[h.parameter];
                complete = false;
                h.market.time = e.time;
                let branches = match h.market.event_branches(
                    p.channels[e.channel].kind,
                    &e.mark,
                    &model.cancellations[h.parameter],
                    budget,
                ) {
                    Ok(b) => b,
                    Err(e) if leaves_depth_support(&e) => {
                        dropped.push(h);
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                for (market, weight) in branches {
                    let mut branch = h.clone();
                    branch.market = market;
                    branch.weight *= weight;
                    branch.checkpoints.push(Checkpoint {
                        market: branch.market.clone(),
                        parameter: branch.parameter,
                    });
                    next.push(branch);
                }
            } else {
                h.market.time = end;
                next.push(h);
            }
        }
        if next.len() > budget.states {
            *resampled_mass += next.iter().map(|h| h.weight).sum::<f64>();
            next = resample(&next, budget.states, rng)?;
        }
        if complete {
            return Ok((next, dropped));
        }
        paths = next;
    }
    Err("joint bridge event budget exhausted".into())
}

/// Parameters remain fixed within a path. Posterior weights represent parameter
/// uncertainty, not a latent regime that can jump or reset history mid-rollout.
pub fn advance_kernel(
    model: &HiddenModel,
    h: &mut Hypothesis,
    end: f64,
    rng: &mut Random,
    budget: &Budget,
) -> Result<Option<LatentEvent>> {
    let p = model
        .parameters
        .get(h.parameter)
        .ok_or("posterior parameter version mismatch")?;
    h.memory.validate(p)?;
    if !end.is_finite() || end < h.market.time || h.memory.time != h.market.time {
        return Err("invalid shared kernel clocks".into());
    }
    let event = next_event(p, &mut h.memory, &h.market, end, rng, budget)?;
    if let Some(event) = &event {
        if h.history.len() >= budget.events {
            return Err("warm-up history capacity exhausted".into());
        }
        h.market.time = event.time;
        h.history.push(event.clone());
    } else {
        h.market.time = end;
    }
    Ok(event)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::joint::hawkes::{Channel, EventKind, MarkBin, MarkLaw};
    use crate::joint::market::{Level, Owner, Segment};

    const FILL_RATE: f64 = 0.5;
    const NOTIFY_RATE: f64 = 5.0;

    pub(crate) fn budget() -> Budget {
        Budget {
            events: 10_000,
            states: 20_000,
            iterations: 1000,
            tolerance: 1e-9,
        }
    }
    /// Unit-quantity consumption of the bid at constant rate FILL_RATE.
    pub(crate) fn model() -> HiddenModel {
        HiddenModel {
            parameters: vec![Parameters {
                beta: vec![1.0],
                excitation: vec![vec![vec![0.0]]],
                channels: vec![Channel {
                    kind: EventKind::ConsumeBid,
                    cap: 2.0 * FILL_RATE,
                    weights: vec![0.0; 8],
                    mark_scale: 1.0,
                    marks: MarkLaw {
                        bins: vec![MarkBin {
                            lower: 1,
                            upper: 1,
                            offset: 0,
                            probability: 1.0 - 1e-12,
                        }],
                        tail_start: 2,
                        tail_probability: 1e-12,
                        tail_success: 0.5,
                        tail_offset: 0,
                    },
                }],
            }],
            prior: vec![1.0],
            cancellations: vec![Cancellation {
                age_coefficient: 0.0,
                rank_coefficient: 0.0,
            }],
            deliveries: vec![Hazard {
                knots: vec![0.0],
                log_rates: vec![NOTIFY_RATE.ln()],
                coefficients: vec![],
            }],
            private_latency_features: Some(vec![]),
        }
    }
    /// One own lot alone at the best bid (front of queue), deep external
    /// liquidity behind it and on the ask.
    pub(crate) fn market() -> Market {
        let external = |q| Level {
            segments: vec![Segment {
                owner: Owner::External { born: 0.0 },
                quantity: q,
            }],
        };
        Market {
            time: 0.0,
            bids: BTreeMap::from([
                (98, external(1000)),
                (
                    99,
                    Level {
                        segments: vec![Segment {
                            owner: Owner::Own(OrderKey {
                                id: 1,
                                generation: 0,
                            }),
                            quantity: 1,
                        }],
                    },
                ),
            ]),
            asks: BTreeMap::from([(101, external(1000))]),
            bid_floor: 90,
            ask_ceiling: 120,
            reference: 100.0,
            mark_price: 100.0,
            fills: vec![],
            initial_cumulative: BTreeMap::new(),
            known_orders: BTreeSet::new(),
            trades: BTreeMap::new(),
        }
    }

    /// Thin book (own lot + 5 external lots on the bid) and a consumption
    /// mark law with a geometric tail: a particle whose consumption reaches
    /// the 6 modelled lots leaves the depth support (the next best bid is
    /// unknown). With tail mass `tail`, P(q >= 6) = tail / 16 per take.
    pub(crate) fn thin(tail: f64) -> (HiddenModel, Market) {
        let mut m = model();
        let marks = &mut m.parameters[0].channels[0].marks;
        marks.bins[0].probability = 1.0 - tail;
        marks.tail_probability = tail;
        let mut book = market();
        book.bids.get_mut(&98).unwrap().segments[0].quantity = 5;
        (m, book)
    }
    fn silent(received: f64) -> Observation {
        Observation {
            local_sequence: 1,
            received_at: received,
            source_lower: received,
            source_upper: received,
            depth: vec![],
            trades: vec![],
            private: vec![],
            source: "public".into(),
            latency_features: vec![],
        }
    }

    /// #1 (second half): one particle drawing a take beyond the modelled
    /// depth used to fail the whole update. Its mass is now reported as the
    /// explicit unsupported mass epsilon, the posterior is conditioned on
    /// staying in support, and the reported evidence is the in-support
    /// lower bound Z_in <= Z <= Z_in + epsilon L_max.
    #[test]
    fn particles_beyond_modelled_depth_become_reported_unsupported_mass() {
        let (model, book) = thin(0.02);
        let mut belief = Belief::new(&model, book, &budget()).unwrap();
        let mut rng = Random::new(3);
        let d = belief
            .update(&model, &silent(1.0), 20_000, &mut rng, &budget())
            .unwrap();
        // epsilon is the probability that the cumulative consumption reaches
        // the 6 modelled lots by r = 1: one take of q >= 6 (P = 0.00125 per
        // take) or several takes adding up, about 1.05e-3 exactly (not the
        // single-take P(N >= 1) * P(q >= 6) = 5e-4).
        assert!(
            d.unsupported_mass > 0.0 && d.unsupported_mass < 0.01,
            "{}",
            d.unsupported_mass
        );
        assert!(d.unsupported_mass <= MAXIMUM_UNSUPPORTED_MASS);
        let total: f64 = belief.hypotheses.iter().map(|h| h.weight).sum();
        assert!((total - 1.0).abs() < 1e-9);
        assert_eq!(belief.diagnostics.unsupported_mass, d.unsupported_mass);
    }

    /// Above MAXIMUM_UNSUPPORTED_MASS the update fails closed and the old
    /// posterior is retained.
    #[test]
    fn too_much_unsupported_mass_fails_closed() {
        let (model, book) = thin(0.9);
        let mut belief = Belief::new(&model, book, &budget()).unwrap();
        let before = serde_json::to_string(&belief).unwrap();
        let mut rng = Random::new(3);
        let e = belief
            .update(&model, &silent(1.0), 20_000, &mut rng, &budget())
            .unwrap_err();
        assert!(e.contains("unsupported"), "{e}");
        assert_eq!(serde_json::to_string(&belief).unwrap(), before);
    }

    /// Review counterexample: the prior unsupported mass is small but the
    /// observation is explained mostly by the dropped paths. thin(0.1),
    /// observed at r = 1: no private report and the bid at 98 holds at most
    /// one lot, i.e. 5 of the 6 modelled lots were consumed. In support only
    /// consumption exactly 5 matches; a sweep (consumption >= 6) leaves the
    /// modelled depth, after which the next level is unknown and the
    /// observation can match. An independent simulation (2e6 paths) gives
    /// epsilon = 0.0054 but P(swept | observation) = 0.51 and
    /// ln Z - ln Z_in = 0.72; the in-support posterior said 0. The update
    /// must fail closed on rho = epsilon L_max / Z_in, not pass on epsilon.
    #[test]
    fn unsupported_paths_that_explain_the_observation_fail_closed() {
        let (model, book) = thin(0.1);
        let mut belief = Belief::new(&model, book, &budget()).unwrap();
        let before = serde_json::to_string(&belief).unwrap();
        let mut observation = silent(1.0);
        observation.depth = vec![DepthEvidence {
            side: 1,
            price: 98,
            lower: 0,
            upper: 1,
        }];
        // The prior gate alone admits this update.
        let mut probe = belief.hypotheses.clone();
        let mut rng = Random::new(5);
        let propagated: f64 = probe.iter().map(|h| h.weight).sum();
        let mut unsupported = 0.0;
        probe = propagate_supported(
            resample(&probe, 20_000, &mut rng).unwrap(),
            &model,
            1.0,
            &mut rng,
            &budget(),
            &mut 0.0,
            &mut unsupported,
        )
        .unwrap();
        assert!(!probe.is_empty());
        let epsilon = unsupported / propagated;
        assert!(
            epsilon > 0.0 && epsilon < MAXIMUM_UNSUPPORTED_MASS,
            "{epsilon}"
        );
        let mut rng = Random::new(5);
        let e = belief
            .update(&model, &observation, 20_000, &mut rng, &budget())
            .unwrap_err();
        assert!(e.contains("unsupported evidence"), "{e}");
        assert_eq!(serde_json::to_string(&belief).unwrap(), before);
    }

    /// A small dropped mass on an observation the supported paths explain
    /// well passes, and the evidence bound is reported:
    /// rho <= MAXIMUM_UNSUPPORTED_EVIDENCE_RATIO and the gap is ln(1 + rho).
    #[test]
    fn small_unsupported_evidence_is_reported_with_its_bound() {
        let (model, book) = thin(0.02);
        let mut belief = Belief::new(&model, book, &budget()).unwrap();
        let mut rng = Random::new(3);
        let d = belief
            .update(&model, &silent(1.0), 20_000, &mut rng, &budget())
            .unwrap();
        assert!(d.unsupported_evidence_ratio > 0.0);
        assert!(d.unsupported_evidence_ratio <= MAXIMUM_UNSUPPORTED_EVIDENCE_RATIO);
        // Z_in is about P(silence) ~ 0.65 of the propagated mass, so rho is
        // about epsilon / 0.65.
        assert!(
            d.unsupported_evidence_ratio > d.unsupported_mass
                && d.unsupported_evidence_ratio < 3.0 * d.unsupported_mass,
            "{} vs {}",
            d.unsupported_evidence_ratio,
            d.unsupported_mass
        );
        assert_eq!(
            d.log_evidence_gap_bound,
            d.unsupported_evidence_ratio.ln_1p()
        );
    }

    /// Independent check of rho against exact sums (scratch script
    /// support_bound.py: Poisson(0.5) takes, mark law of thin(0.05), six
    /// modelled lots, report silence exp(-5 (1 - first take))): for a silent
    /// batch at r = 1, epsilon = 0.00265 and Z_in = 0.674, so
    /// rho = epsilon / Z_in = 0.00393 (the dropped paths' true share is
    /// 0.00043: the bound ignores their silence penalty). About 53 of the
    /// 20 000 paths are dropped, so the estimate is within 50% of the exact
    /// value (3.6 standard deviations).
    #[test]
    fn unsupported_evidence_ratio_matches_the_exact_value() {
        let (model, book) = thin(0.05);
        let mut belief = Belief::new(&model, book, &budget()).unwrap();
        let mut rng = Random::new(17);
        let d = belief
            .update(&model, &silent(1.0), 20_000, &mut rng, &budget())
            .unwrap();
        assert!(
            (d.unsupported_mass / 0.00265 - 1.0).abs() < 0.5,
            "{}",
            d.unsupported_mass
        );
        assert!(
            (d.unsupported_evidence_ratio / 0.00393 - 1.0).abs() < 0.5,
            "{}",
            d.unsupported_evidence_ratio
        );
    }

    /// Review counterexample: a bound applied per update to the
    /// paths dropped in that update only, forgetting the dropped mass
    /// afterwards, fails. thin(0.08): batch 1 at r = 1 is silent, so rho_1 =
    /// epsilon / Z_in = 0.0064 passes and the swept paths are discarded.
    /// Batch 2 arrives at the same instant with the depth evidence of the
    /// first counterexample (at most one lot left at 98). No path leaves
    /// support in batch 2, so rho_2 = 0 and the update passes, although the
    /// paths dropped in batch 1 explain the two batches together about as
    /// well as the supported ones: exact sums give
    /// P(swept | batch 1, batch 2) up to 0.51, against the reported bound
    /// rho_1 / (1 + rho_1) = 0.0063. The posterior odds bound has to be
    /// carried across updates,
    ///   R_t = (R_{t-1} L_out,t + epsilon_t L_max,t) / Z_in,t,
    /// with L_out,t the largest likelihood of batch t on a path that already
    /// left (indicators at most 1, delivery density, refunds), failing
    /// closed on R_t and reporting ln(1 + R_t) as the cumulative evidence
    /// gap (sum_t ln(1 + rho_t) is not a bound on it).
    #[test]
    fn unsupported_paths_dropped_earlier_still_bound_later_updates() {
        let (model, book) = thin(0.08);
        let mut belief = Belief::new(&model, book, &budget()).unwrap();
        let mut rng = Random::new(5);
        let first = belief
            .update(&model, &silent(1.0), 20_000, &mut rng, &budget())
            .unwrap();
        assert!(first.unsupported_mass > 0.0);
        let mut second = silent(1.0);
        second.local_sequence = 2;
        second.depth = vec![DepthEvidence {
            side: 1,
            price: 98,
            lower: 0,
            upper: 1,
        }];
        match belief.update(&model, &second, 20_000, &mut rng, &budget()) {
            Err(e) => assert!(e.contains("unsupported"), "{e}"),
            Ok(d) => panic!(
                "accepted with rho = {} after dropping {} in the previous update",
                d.unsupported_evidence_ratio, first.unsupported_mass
            ),
        }
    }

    /// `report_refund_bound` (review gap: multiplying it by 0 passed every
    /// test). A dropped path holding an unconfirmed fill at t_f before the
    /// previous batch can have its earlier silence penalty refunded later:
    /// with the report hazard kappa = NOTIFY_RATE the bound is
    /// H(previous - t_f) = kappa (previous - t_f) per such fill, here
    /// 5 * (0.5 - 0.2) + 5 * (0.5 - 0.4) = 2.0 for two fills of order 1 at
    /// 0.2 and 0.4 with previous = 0.5. A fill at or after `previous` was
    /// never charged (0), and confirmed lots are not refunded.
    #[test]
    fn refund_bound_sums_the_hazard_of_unconfirmed_fills_before_the_previous_batch() {
        let model = model();
        let belief = Belief::new(&model, market(), &budget()).unwrap();
        let mut h = belief.hypotheses[0].clone();
        let key = OrderKey {
            id: 1,
            generation: 0,
        };
        let fill = |time: f64| crate::joint::market::Fill {
            key: key.clone(),
            side: 1,
            price: 99,
            quantity: 1,
            time,
        };
        h.market.fills = vec![fill(0.2), fill(0.4), fill(0.6)];
        let bound = report_refund_bound(&model, &h, 0.5).unwrap();
        assert!((bound - 2.0).abs() < 1e-12, "{bound}");
        // The first lot is confirmed: only the fill at 0.4 can be refunded.
        h.notified.insert(1, 1);
        let bound = report_refund_bound(&model, &h, 0.5).unwrap();
        assert!((bound - 0.5).abs() < 1e-12, "{bound}");
        h.notified.insert(1, 3);
        assert_eq!(report_refund_bound(&model, &h, 0.5).unwrap(), 0.0);
        // Without held fills there is nothing to refund.
        h.market.fills.clear();
        h.notified.clear();
        assert_eq!(report_refund_bound(&model, &h, 0.5).unwrap(), 0.0);
    }

    /// Two latent states at r = 1: own lot filled at T ~ Exp(lambda) (T < r)
    /// or not. No private report arrived by r, and a report follows a fill
    /// after Exp(kappa). Exactly,
    ///   P(filled, silent) = int_0^r lambda e^{-lambda t} e^{-kappa (r-t)} dt
    ///                     = lambda e^{-kappa r} (e^{(kappa-lambda) r} - 1)/(kappa - lambda),
    ///   P(unfilled)       = e^{-lambda r},
    /// so P(filled | silence) = 0.0990 for lambda=0.5, kappa=5, while the
    /// prior P(filled) = 1 - e^{-0.5} = 0.393.
    #[test]
    fn silence_of_private_reports_is_evidence_against_fills() {
        let model = model();
        let mut belief = Belief::new(&model, market(), &budget()).unwrap();
        let observation = Observation {
            local_sequence: 1,
            received_at: 1.0,
            source_lower: 1.0,
            source_upper: 1.0,
            depth: vec![],
            trades: vec![],
            private: vec![],
            source: "public".into(),
            latency_features: vec![],
        };
        let mut rng = Random::new(9);
        belief
            .update(&model, &observation, 20_000, &mut rng, &budget())
            .unwrap();
        let filled: f64 = belief
            .hypotheses
            .iter()
            .filter(|h| h.market.cumulative(1).unwrap() > 0)
            .map(|h| h.weight)
            .sum();
        let (l, k, r) = (FILL_RATE, NOTIFY_RATE, 1.0_f64);
        let joint = l * (-k * r).exp() * (((k - l) * r).exp() - 1.0) / (k - l);
        let exact = joint / (joint + (-l * r).exp());
        assert!(
            (filled - exact).abs() < 0.01,
            "posterior {filled} vs exact {exact}"
        );
    }

    fn batch(
        sequence: u64,
        received: f64,
        source: f64,
        private: Vec<PrivateEvidence>,
    ) -> Observation {
        Observation {
            local_sequence: sequence,
            received_at: received,
            source_lower: source,
            source_upper: source,
            depth: vec![],
            trades: vec![],
            private,
            source: if sequence == 9 {
                "private".into()
            } else {
                "public".into()
            },
            latency_features: vec![],
        }
    }

    /// Independent acceptance check (reviewer). Silence must telescope over
    /// batches: after silent batches at r = 0.5 and r = 1 the weight of a
    /// path filled at T is exp(-kappa (1 - T)), the same as one batch at
    /// r = 1, so P(filled | silence to 1) is again 0.0990.
    #[test]
    fn silence_telescopes_over_several_batches() {
        let model = model();
        let mut belief = Belief::new(&model, market(), &budget()).unwrap();
        let mut rng = Random::new(21);
        for (sequence, r) in [(1, 0.5), (2, 1.0)] {
            belief
                .update(
                    &model,
                    &batch(sequence, r, r, vec![]),
                    20_000,
                    &mut rng,
                    &budget(),
                )
                .unwrap();
        }
        let filled: f64 = belief
            .hypotheses
            .iter()
            .filter(|h| h.market.cumulative(1).unwrap() > 0)
            .map(|h| h.weight)
            .sum();
        let (l, k, r) = (FILL_RATE, NOTIFY_RATE, 1.0_f64);
        let joint = l * (-k * r).exp() * (((k - l) * r).exp() - 1.0) / (k - l);
        let exact = joint / (joint + (-l * r).exp());
        assert!(
            (filled - exact).abs() < 0.012,
            "posterior {filled} vs exact {exact}"
        );
    }

    /// Independent acceptance check (reviewer). A report received at r = 1
    /// for a match stamped s = 0.8 has likelihood
    ///   P(T <= s) * f(r - s),  f(d) = kappa exp(-kappa d),
    /// under the filter's checkpoint semantics (cumulative fill at s equals
    /// the reported one). An intermediate silent batch at 0.5 adds only its
    /// own delivery density kappa (delay 0): the silence it charged to paths
    /// filled before 0.5 must be removed when the report arrives, otherwise
    /// those paths are penalised twice (once by exp(-H) and again by f).
    /// The total evidence is then ln(kappa) larger than the one-batch value
    /// and the posterior of the fill time is the prior restricted to T <= s.
    #[test]
    fn a_report_removes_the_silence_charged_before_it() {
        let model = model();
        let report = || {
            vec![PrivateEvidence {
                key: OrderKey {
                    id: 1,
                    generation: 0,
                },
                cumulative: 1,
            }]
        };
        let (l, k) = (FILL_RATE, NOTIFY_RATE);
        let exact = (-(-l * 0.8_f64).exp_m1()).ln() + k.ln() - k * 0.2;
        let mut rng = Random::new(22);
        let mut direct = Belief::new(&model, market(), &budget()).unwrap();
        let one = direct
            .update(
                &model,
                &batch(9, 1.0, 0.8, report()),
                20_000,
                &mut rng,
                &budget(),
            )
            .unwrap()
            .log_evidence;
        assert!((one - exact).abs() < 0.05, "{one} vs {exact}");
        let mut staged = Belief::new(&model, market(), &budget()).unwrap();
        let silent = staged
            .update(
                &model,
                &batch(1, 0.5, 0.5, vec![]),
                20_000,
                &mut rng,
                &budget(),
            )
            .unwrap()
            .log_evidence;
        let reported = staged
            .update(
                &model,
                &batch(9, 1.0, 0.8, report()),
                20_000,
                &mut rng,
                &budget(),
            )
            .unwrap()
            .log_evidence;
        assert!(
            (silent + reported - k.ln() - exact).abs() < 0.08,
            "{} vs {exact}",
            silent + reported - k.ln()
        );
        // Fill time posterior = prior restricted to T <= 0.8.
        let early: f64 = staged
            .hypotheses
            .iter()
            .filter(|h| h.market.fills.iter().any(|f| f.time <= 0.4))
            .map(|h| h.weight)
            .sum();
        let expected = (-(-l * 0.4_f64).exp_m1()) / (-(-l * 0.8_f64).exp_m1());
        assert!((early - expected).abs() < 0.03, "{early} vs {expected}");
    }

    /// Independent acceptance check (second reviewer): a LONG silence. Four
    /// silent batches at r = 1, 2, 3, 4 with fill rate lambda = 0.5 and report
    /// hazard kappa = 5. Exactly (two latent states, filled at T or not),
    ///   P(filled, silent to r) = lambda (e^{-lambda r} - e^{-kappa r})/(kappa - lambda),
    ///   P(unfilled at r)       = e^{-lambda r},
    /// so P(filled | silence to 4) = 0.1000 (the limit lambda/kappa: only
    /// fills in the last ~1/kappa can still be unreported), while the prior
    /// is 1 - e^{-2} = 0.865. Each batch also carries its own delivery
    /// density kappa (delay 0), so sum_t ln Z_t - 4 ln kappa must equal
    /// ln P(silence to 4) = ln(0.15037) = -1.8946: the per-batch survival
    /// increments telescope and nothing is charged twice across resampling.
    #[test]
    fn long_silence_matches_the_exact_two_state_posterior() {
        let model = model();
        let mut belief = Belief::new(&model, market(), &budget()).unwrap();
        let mut rng = Random::new(31);
        let mut evidence = 0.0;
        for (sequence, r) in [(1, 1.0), (2, 2.0), (3, 3.0), (4, 4.0)] {
            evidence += belief
                .update(
                    &model,
                    &batch(sequence, r, r, vec![]),
                    20_000,
                    &mut rng,
                    &budget(),
                )
                .unwrap()
                .log_evidence;
        }
        let filled: f64 = belief
            .hypotheses
            .iter()
            .filter(|h| h.market.cumulative(1).unwrap() > 0)
            .map(|h| h.weight)
            .sum();
        let (l, k, r) = (FILL_RATE, NOTIFY_RATE, 4.0_f64);
        let joint = l * ((-l * r).exp() - (-k * r).exp()) / (k - l);
        let silent = joint + (-l * r).exp();
        let exact = joint / silent;
        assert!((exact - 0.1).abs() < 1e-3);
        assert!(
            (filled - exact).abs() < 0.015,
            "posterior {filled} vs exact {exact}"
        );
        assert!(
            (evidence - 4.0 * k.ln() - silent.ln()).abs() < 0.05,
            "log evidence {} vs exact {}",
            evidence - 4.0 * k.ln(),
            silent.ln()
        );
    }
}
