//! One conditional public price per committed cut. Counts are marks, not packets.
use super::{model::Model, select::ControlInputs, snapshot::LocalContinuation};
use crate::Result;
mod calibration;

/// Only excess marks displace the mid. The recurrent background carries
/// turnover and quadratic variation even when its directional surprise is zero.
fn excess(n: f64, rate: f64, ns: u64) -> f64 {
    (-rate).mul_add(ns as f64 * 1e-9, n)
}

fn support_ns(seconds:f64)->Result<u64>{
    if !(seconds.is_finite() && seconds>0.) {return Err("invalid response support".into());}
    let mut ns=(seconds*1e9).floor() as u64;
    if ns as f64*1e-9>seconds {ns=ns.saturating_sub(1);}
    if ns==0{return Err("no supported price prediction interval".into());}
    Ok(ns)
}

pub(crate) use calibration::Calibration;

/// All variances and covariances are in tick². Signed innovation components
/// are count surprises, imbalance repricing and unexplained price change,
/// all scaled as published. Their sum is the paired final error.
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceRisk {
    /// Coefficients of the imbalance and Hawkes displacements in the price,
    /// and those two displacements.
    pub weights: [f64; 2],
    pub forecast_ticks: [f64; 2],
    /// Variance from the imbalance intensities and from the coefficients.
    pub imbalance: f64,
    pub combination: f64,
    /// Four parameter parts, impact, imbalance, combination.
    pub estimator_sigma_ticks: [f64; 7],
    pub variance_bounds: [f64; 2],
    /// Upper cross contribution for unidentified dependence across estimators.
    pub dependence_upper: f64,
    pub parameter: f64,
    /// Online weights and excitation, mark law, multiplicity, joint batch shape.
    pub parameter_parts: [f64; 4],
    pub unresolved_sensitivity_ticks: f64,
    pub impact: f64,
    pub impact_diagonal: f64,
    pub impact_cross: f64,
    pub joint_mass: f64,
    pub validation_bias: f64,
    pub innovation_means: [f64; 3],
    pub innovation_covariance: [[f64; 3]; 3],
    pub count_diagonal_mse: f64,
    pub count_cross_mse: f64,
    pub validation_windows: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Timing {
    pub source: super::model::CommandLawSource,
    pub operation: usize,
    pub mean_ns: u64,
    pub last_ns: u64,
    pub shift_variance: f64,
    pub expected_qv: f64,
    pub sensitivity_ns: u64,
    pub unresolved_sensitivity_ticks: f64,
    pub uncertainty_ticks: [f64; 2],
}

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub channel: usize,
    pub lots_per_mark: f64,
    pub through_ns: u64,
    pub lots: f64,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LevelForecast {
    pub trade_lots: [f64; 2],
    pub public_depth: [Option<f64>; 2],
    pub public_service: [Option<f64>; 2],
    pub service: [Option<f64>; 2],
    pub release: [Option<Release>; 2],
    pub service_coverage: [Option<f64>; 2],
    pub external_depth: [Option<i64>; 2],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fair {
    pub partial_depth: bool,
    pub amend: Option<[bool; 2]>,
    pub risk: PriceRisk,
    pub excitation_dominant: bool,
    /// Empty for public as-of pricing. Timing.source identifies operation-specific samples.
    pub timing: Vec<Timing>,
    pub entry_clock_supported: [bool; 2],
    pub service_ns: u64,
    pub inventory_horizon_ns: u64,
    pub inventory_qv: Option<f64>,
    pub entry_ns: [u64; 2],
    pub side_lag_ns: [u64; 2],
    pub ladder: Vec<LevelForecast>,
    /// Measured public pricing horizon, independent of available actions.
    #[serde(deserialize_with = "Option::deserialize")]
    pub public_horizon_ns: Option<u64>,
    pub horizon_ns: u64,
    pub mid: f64,
    /// Hawkes projection alone.
    pub raw: f64,
    /// Published price: midpoint plus the weighted displacements.
    pub price: f64,
    pub paired_windows: u64,
    pub effective_windows: f64,
    pub uncertainty_ticks: f64,
    pub impact_se_ticks: f64,
    pub mid_mse: f64,
    pub price_mse: f64,
    pub fair_skill: Option<f64>,
    pub class_support: [f64; 2],
    pub distinct_time_mass: [f64; 2],
    pub ordinary_lots: [f64; 2],
    pub error_rate: f64,
    pub lag_qv: f64,
    pub side_lag_qv: [f64; 2],
    pub side_impact_se_ticks: [f64; 2],
    pub downside_mse: [f64; 2],
    pub horizon_qv: f64,
    // All arrays in passive bid, ask order (aggressive sell, buy).
    pub intensity: [f64; 2],
    pub baseline: [f64; 2],
    pub marks: [f64; 2],
    pub jump_ticks: [f64; 2],
    /// Signed contributions to raw - mid. The class adjustment below is
    /// already included in these numbers, never added to the price again.
    pub raw_contribution_ticks: [f64; 2],
    pub class_adjustment_ticks: [f64; 2],
    pub jump_second_moment: [Option<f64>; 2],
    pub flow_lots: [f64; 2],
    pub ordinary_fraction: [Option<f64>; 2],
}

type Counts = std::collections::BTreeMap<u64, std::sync::Arc<[f64]>>;

/// Reuse the exact cut that produced the quote for reverse queue pricing.
pub(crate) struct Integrals {
    operator: std::sync::Arc<crate::joint::response::ResponseOperator>,
    base: Vec<f64>,
    counts: Counts,
    levels: Vec<[EventLaw; 2]>,
}

/// Signed depth counts, evaluated separately at each effective delay.
#[derive(Default)]
struct EventLaw {
    depth_channels: Vec<(usize, f64)>,
}

pub(crate) struct ServiceClock<'a> {
    pub(super) paths: Option<&'a std::sync::Arc<[super::model::ServicePath]>>,
    levels: Vec<[EventLaw; 2]>,
    operator: std::sync::Arc<crate::joint::response::ResponseOperator>,
    memory: &'a [Vec<f64>],
    base: Vec<f64>,
    pub(super) delays: [&'a [(f64, f64)]; 2],
    pub(super) cancel_ns: Option<u64>,
    pub(super) restart_ns: [Option<u64>;2],
    counts: std::cell::RefCell<Counts>,
    knots: Vec<u64>,
}
// Conditional on successful withdrawal. An in-flight Cancel already
// consumes the withdrawal leg. This clock never releases account liability.
fn restart_delay(pending: Option<(usize, u64)>, latest: impl Fn(usize) -> Option<u64>) -> Option<u64> {
    let post = latest(0)?;
    let Some((op, elapsed)) = pending else {
        return latest(1)?.checked_add(post);
    };
    let remaining = latest(op)?.checked_sub(elapsed).filter(|t| *t > 0)?;
    let withdrawn = if op == 1 { remaining } else { remaining.checked_add(latest(1)?)? };
    withdrawn.checked_add(post)
}

#[test]
fn restart_counts_each_withdrawal_once() {
    let delay = |pending| restart_delay(pending, |op| Some([3, 7, 5][op]));
    assert_eq!(delay(None), Some(10));
    assert_eq!(delay(Some((1, 2))), Some(8));
    assert_eq!(delay(Some((2, 2))), Some(13));
    assert_eq!(delay(Some((0, 2))), Some(11));
    assert_eq!(delay(Some((1, 7))), None);
}

impl<'a> ServiceClock<'a> {

    fn event_law(&self, r: &Release, s: usize) -> Option<&EventLaw> {
        self.levels.get(r.channel / 6)?.get(s)
    }

    pub(super) fn depth_at(&self, row: &LevelForecast, s: usize, t: u64) -> Option<f64> {
        let law = self.event_law(row.release[s].as_ref()?, s)?;
        let mut depth = row.external_depth[s]? as f64;
        // The net depth channels already include trades. Never deduct them twice.
        if t > 0 {
            for &(channel, signed_lots) in &law.depth_channels {
                depth += self.count(channel, t)? * signed_lots;
            }
        }
        (depth >= 0. && depth.is_finite()).then_some(depth)
    }

    pub(super) fn service_knots(&self, r: &Release) -> Option<Vec<(u64,f64)>> {
        let cache = self.counts.borrow();
        let mut path = Vec::with_capacity(self.knots.len()+1);
        path.push((0,0.));
        for &t in &self.knots {
            path.push((t,cache.get(&t)?.get(r.channel)? * r.lots_per_mark));
        }
        (path.last()? == &(r.through_ns,r.lots)).then_some(path)
    }

    pub(super) fn count(&self, j: usize, t: u64) -> Option<f64> {
        let mut cache = self.counts.borrow_mut();
        let counts = match cache.entry(t) {
            std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
            std::collections::btree_map::Entry::Vacant(slot) => slot.insert(
                self.operator.conditional_marks(self.memory, &self.base, t).ok()?.into(),
            ),
        };
        counts.get(j).copied()
    }
    pub fn new(i: &'a ControlInputs<'_>, model: &'a Model, f: &Fair, integrals: Integrals) -> Result<Self> {
        let Integrals { operator, base, counts, levels } = integrals;
        let latency = model
            .execution
            .confirmation_latency
            .as_ref()
            .ok_or("missing command clocks")?;
        let delays = f
            .amend
            .ok_or("missing entry operations")?
            .map(|a| latency.clock(if a { 2 } else { 0 }));
        let latest = |op:usize| {
            let lag=(latency.clock(op).last()?.0*1e9).ceil() as u64;
            Some(match latency.basis[op].source {
                super::model::CommandLawSource::PlanningEnvelope{timeout_ns,..}
                    if op==1 => lag.max(timeout_ns),
                _ => lag,
            })
        };
        Ok(Self {
            operator,
            levels,
            paths:model.execution.service.as_ref().map(|s|&s.paths),
            memory: &i.memory,
            base,
            delays,
            cancel_ns:latest(1),
            // No current queue credit. Budget the in-flight operation,
            // a confirmed withdrawal and a new Post in sequence.
            restart_ns: [0,1].map(|s| {
                restart_delay(i.pending_clock[s], latest)
            }),
            knots: counts.keys().copied().filter(|&t| t > 0 && t <= f.inventory_horizon_ns).collect(),
            counts: std::cell::RefCell::new(counts),
        })
    }
}

// Per-cut sufficient statistics for observed service.
#[derive(Default)]
struct ServiceClass {
    exposure: f64,
    volume: f64,
    ordinary: f64,
    allocated: f64,
    covered: f64,
}

struct LevelEvidence {
    classes: Vec<ServiceClass>,
    classified: f64,
}

pub(crate) struct Projection<'a> {
    model: &'a Model,
}

impl<'a> Projection<'a> {
    pub(crate) fn new(model: &'a Model) -> Self {
        Self { model }
    }

    fn collect_service(model: &Model, row: usize, d: usize, s: usize) -> Result<Option<LevelEvidence>> {
        let response = model.public_response.as_deref().map_err(Clone::clone)?;
        let joint = response
            .joint_classes
            .get(row)
            .ok_or("missing joint mark classes")?;
        let classes = response.classes.get(row).ok_or("missing impact classes")?;
        if classes.is_empty() { return Ok(None); }
        let Some(law) = model.execution.service.as_ref() else {
            return Ok(None);
        };
        let mut evidence = LevelEvidence {
            classes: (0..classes.len()).map(|_| ServiceClass::default()).collect(),
            classified: 0.,
        };
        let offset = if s == 0 { -(d as i64) } else { d as i64 };
        let mut exposure = 0.;
        for cell in joint {
            exposure += cell.weight;
            let Some(lower) = cell.ordinary_lower_lots else { continue };
            let Ok(index) = classes.binary_search_by_key(&lower, |class| class.lower_lots) else {
                continue;
            };
            evidence.classified += cell.weight;
            let totals = &mut evidence.classes[index];
            totals.exposure += cell.weight;
            for (mark, w) in &cell.aligned_marks {
                if mark.price_offset_ticks != offset {
                    return Err("misaligned service price level".into());
                }
                let Some(n) = mark.ordinary_lots else { return Ok(None) };
                totals.volume += *w * mark.total_lots as f64;
                totals.ordinary += *w * n as f64;
                if n == 0 {
                    totals.covered += *w;
                } else if let Some(probability) = law.public_print(s, d as i64, n as u64) {
                    totals.allocated += *w * n as f64 * probability;
                    totals.covered += *w;
                }
            }
        }
        if !(exposure.is_finite() && evidence.classified > 0.) { return Ok(None); }
        evidence.classified /= exposure;
        Ok(Some(evidence))
    }

    fn level_service(
        &mut self,
        cut: &crate::joint::response::ImpactCut,
        d: usize,
        s: usize,
    ) -> Result<(Option<(f64, f64, f64)>, Option<f64>)> {
        let row = 2 * d + 1 - s;
        let Some(evidence) = Self::collect_service(self.model, row, d, s)? else {
            return Ok((None, None));
        };
        let probabilities = cut.ordinary_probabilities.get(row)
            .filter(|p| p.len() == evidence.classes.len())
            .ok_or("price and service class coordinates differ")?;
        let (mut total, mut ordinary, mut served, mut supported) = (0., 0., 0., 0.);
        for (class, &p) in evidence.classes.iter().zip(probabilities) {
            if class.exposure <= 0. { continue; }
            let weight = evidence.classified * p / class.exposure;
            total += weight * class.volume;
            ordinary += weight * class.ordinary;
            served += weight * class.allocated;
            supported += weight * class.covered;
        }
        if !(total.is_finite() && total > 0. && supported > 0.) {
            return Ok((None, Some(supported.min(1.))));
        }
        if !(0.0..=1.0).contains(&(served / total)) || !(0.0..=1.0).contains(&(ordinary / total)) {
            return Err("invalid conditional service moments".into());
        }
        Ok((
            Some((
                served,
                ordinary,
                total,
            )),
            Some(supported.min(1.)),
        ))
    }

    pub(crate) fn project(&mut self, i: &ControlInputs<'_>, c: &LocalContinuation) -> Result<(Fair, Integrals)> {
        let mid = match i.mid_bounds {
            Some([lo,hi]) => (lo+hi)*0.5,
            None => (i.touch.bid_ticks as f64 + i.touch.ask_ticks as f64) * 0.5,
        };
        let limit = c.operating_end_ns.saturating_sub(c.table_ns(i.now_ns)).min(
            i.earliest_funding_ns
                .saturating_sub(i.now_ns)
                .saturating_sub(1),
        );
        let amend = [0, 1].map(|s| {
            i.orders
                .iter()
                .any(|o| o.remaining_lots > 0 && usize::from(o.side < 0) == s)
        });
        let (mut f,integrals) = self.projection(
            mid,
            &i.memory,
            i.features.as_deref().ok_or("missing market features")?,
            &i.calibration,
            Some(amend),
            limit,
        )?;
        if let Some([lo,hi]) = i.mid_bounds {
            f.partial_depth = true;
            // Masked logits may still estimate service and timing. A
            // missing imbalance must not confer a directional price edge.
            i.calibration.use_masked_mid(&mut f)?;
            let radius = (hi-lo)*0.5;
            f.uncertainty_ticks += radius;
            for clock in &mut f.timing {
                for u in &mut clock.uncertainty_ticks { *u += radius; }
            }
        }
        for (d, level) in f.ladder.iter_mut().enumerate() {
            for s in 0..2 {
                level.public_depth[s] = if d == 0 {
                    i.displayed_touch[s]
                } else {
                    i.external_ladder.get(d).and_then(|row| row[s])
                }
                .map(|v| v as f64);
                level.external_depth[s] = i.external_ladder.get(d).and_then(|row| row[s]);
            }
        }
        Ok((f,integrals))
    }

    pub(crate) fn projection(
        &mut self,
        mid: f64,
        memory: &[Vec<f64>],
        features: &[f64],
        calibration: &Calibration,
        amend: Option<[bool; 2]>,
        limit: u64,
    ) -> Result<(Fair, Integrals)> {
        let model = self.model;
        let law = &model.market;
        if !law.adaptive_joint() {
            return Err("missing adaptive joint Hawkes law".into());
        }
        let response = model.public_response.as_deref().map_err(Clone::clone)?;
        if response.market_parameters_sha256 != law.parameters_sha256
            || response.impacts.len() != law.parameters.channels.len() / 3
        {
            return Err("price response differs from Hawkes basis".into());
        }
        let (base, rates) = super::condition::intensities(law, memory, features)?;
        let channels = [
            law.channel_for_aggressor(-1)?,
            law.channel_for_aggressor(1)?,
        ];
        let op = response.operator(&law.parameters)?;
        let cut = response.impact_cut(features)?;
        let conditional = &cut.moments;
        op.numerical_check(memory, &base, conditional)?;
        let stationary = &op.stationary;
        let mut timing = Vec::new();
        let mut side_lag_ns = [0; 2];
        let mut early = vec![0.; base.len()];
        let mut lag_qv = 0_f64;

        let inventory_horizon_ns = support_ns(response.maximum_seconds)?;
        let upper = limit.min(inventory_horizon_ns);
        // Economic clocks use the empirical law. Bounds on actual writes stay separate.
        // Cancel exposure has its own measured distribution and hard lifetime.
        let (horizon_ns, scores) = calibration.select(model, upper)?;
        let weights = scores.weights();
        let drift = calibration.drift(horizon_ns, features);
        let mut integrals = Counts::new();
        let mut integrate = |ns| -> Result<std::sync::Arc<[f64]>> {
            let counts = match integrals.entry(ns) {
                std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
                std::collections::btree_map::Entry::Vacant(slot) =>
                    slot.insert(op.conditional_marks(memory, &base, ns)?.into()),
            };
            Ok(std::sync::Arc::clone(counts))
        };
        // Public flow has one support, independent of our order lifetime.
        let service_ns = if amend.is_some() { horizon_ns } else { 0 };
        let total = integrate(horizon_ns)?;
        let mut horizon_impact = None;
        let mut horizon_variance = None;
        let mut entry_ns = [0; 2];
        let mut active = vec![0.; base.len()];
        let mut entry_clock_supported = [false; 2];
        if let Some(amend) = amend {
            let latency = model
                .execution
                .confirmation_latency
                .as_ref()
                .ok_or("missing execution timing evidence")?;
            let operations = amend.map(|v| if v { 2 } else { 0 });
            // Equal clock laws occur during cold start. Evaluate the adjoint
            // once per distinct supported RMS exposure, never per atom.
            let mut sensitivities = std::collections::BTreeMap::new();
            let mut impact_by_clock = std::collections::BTreeMap::new();
            let mut exposure = vec![0.; conditional.len()];
            for operation in 0..3 {
                if operation != 1 && !operations.contains(&operation) {
                    continue;
                }
                let atoms = latency.clock(operation);
                if operation != 1
                    && !atoms.first().is_some_and(|a| ((a.0 * 1e9).ceil() as u64) < horizon_ns)
                {
                    if operation == 0 && !amend.contains(&true) {
                        return Err("entry latency exceeds midpoint horizon".into());
                    }
                    continue;
                }
                let mut duration = 0.;
                let mut flow = vec![0.; base.len()];
                let mass = atoms.iter().map(|a| a.1).sum::<f64>();
                if !mass.is_finite() || mass <= 0. {
                    return Err(format!("missing timing distribution for operation {operation}"));
                }
                let mut mean_ns = 0.;
                let mut second_ns = 0.;
                let mut last_ns = 0;
                let mut qv = 0.;
                let mut shift = 0.;
                let mut shift_variance = 0.;
                let mut atom_mass = 0.;
                let mut impact_variance = [0_f64; 2];
                let mut integrated = vec![0.; base.len()];
                for &(seconds, w) in atoms {
                    let ns = (seconds * 1e9).ceil() as u64;
                    // Beyond support the event cannot contribute service.
                    // Keep its full latency in timing risk and authorization.
                    let probability = w / mass;
                    let supported = ns.min(upper);
                    let counts = integrate(supported)?;
                    // Store each entry cut on the inventory clock, including
                    // delays beyond the shorter price support.
                    if operation != 1 && ns > supported {
                        integrate(ns.min(inventory_horizon_ns))?;
                    }
                    mean_ns += probability * ns as f64;
                    second_ns += probability * (supported as f64).powi(2);
                    last_ns = last_ns.max(ns);
                    let mut change = 0.;
                    for (j, n) in counts.iter().copied().enumerate() {
                        integrated[j] += probability * n;
                        if let Some(row) = law.parameters.channels[j].kind.impact_index() {
                            exposure[row] = excess(n, stationary[j], supported);
                            change += exposure[row] * conditional[row].jump_ticks;
                            qv += probability * n * conditional[row].second;
                        }
                    }
                    // Integrate conditional variances, not the variance of
                    // averaged counts. Retain both the joint shock and the
                    // corresponding aggressor shock without duplicating it.
                    let variance = match impact_by_clock.entry(supported) {
                        std::collections::btree_map::Entry::Occupied(e) => *e.get(),
                        std::collections::btree_map::Entry::Vacant(e) => {
                            let (diag, cross, side) = cut.variance(&exposure)?;
                            if supported == horizon_ns {
                                horizon_impact = Some((diag, cross, side));
                            }
                            *e.insert(side.map(|sigma| (diag + cross).max(sigma * sigma)))
                        }
                    };
                    for s in 0..2 {
                        impact_variance[s] += probability * variance[s];
                    }
                    if operation != 1 && ns < horizon_ns {
                        duration += probability * (horizon_ns - ns) as f64;
                        for j in 0..counts.len() {
                            let n = total[j] - counts[j];
                            if !n.is_finite() || n < 0. {
                                return Err("invalid service integral".into());
                            }
                            flow[j] += probability * n;
                        }
                    }
                    if !probability.is_finite() || probability <= 0. {
                        return Err("invalid latency probability".into());
                    }
                    let next = atom_mass + probability;
                    let delta = change - shift;
                    shift_variance += probability * atom_mass / next * delta * delta;
                    shift += probability / next * delta;
                    atom_mass = next;
                }
                if !shift_variance.is_finite() || !qv.is_finite() || !mean_ns.is_finite() {
                    return Err("nonfinite latency moments".into());
                }
                let mean_ns = mean_ns.ceil() as u64;
                // RMS matches E[(aT)^2] for a locally linear price sensitivity.
                // Re-evaluate the nonlinear propagation at that clock. Timing
                // risk still charges the entire measured lag beyond support.
                let sensitivity_ns = (second_ns.sqrt().ceil() as u64).min(upper);
                let (parameters, unresolved_sensitivity_ticks) = *match sensitivities.entry(sensitivity_ns) {
                    std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::btree_map::Entry::Vacant(e) => {
                        let (parts, unresolved) = op.parameter_variance(
                            law, memory, features, &base, sensitivity_ns, conditional)?;
                        // Reuse the unmerged components only within this exact
                        // cut when the forecast and action clocks coincide.
                        if sensitivity_ns == horizon_ns {
                            horizon_variance = Some((parts, unresolved));
                        }
                        // A null-space derivative has no empirical variance.
                        e.insert((parts.into_iter().map(f64::sqrt).sum::<f64>(), unresolved.sqrt()))
                    }
                };
                // Only the published share of the Hawkes drift can err.
                let uncertainty_ticks = impact_variance.map(|v| weights[1] * (parameters + v.sqrt()));
                if uncertainty_ticks.iter().any(|u| !u.is_finite()) {
                    return Err("nonfinite execution uncertainty".into());
                }
                timing.push(Timing {
                    sensitivity_ns,
                    unresolved_sensitivity_ticks,
                    uncertainty_ticks,
                    source: latency.basis[operation].source,
                    operation,
                    mean_ns,
                    last_ns: match latency.basis[operation].source {
                        super::model::CommandLawSource::PlanningEnvelope { timeout_ns, .. }
                            if operation==1 => last_ns.max(timeout_ns),
                        _ => last_ns,
                    },
                    shift_variance,
                    expected_qv: qv,
                });
                lag_qv = lag_qv.max(qv + shift_variance);

                for side in 0..2 {
                    if operations[side] != operation {
                        continue;
                    }
                    entry_clock_supported[side] = true;
                    entry_ns[side] = duration.ceil() as u64;

                    side_lag_ns[side] = mean_ns;
                    for (j, c) in law.parameters.channels.iter().enumerate() {
                        let resting = match c.kind {
                            crate::joint::hawkes::EventKind::NetDepth { bid, .. } => usize::from(!bid),
                            kind => 1 - kind.trade_direction().ok_or("unmapped ladder channel")?,
                        };
                        if resting == side {
                            active[j] = flow[j];
                            early[j] = integrated[j];
                        }
                    }
                }
            }
        }
        if amend.is_none() {
            active.copy_from_slice(&total);
        }
        let (parameter, unresolved) = match horizon_variance {
            Some(value) => value,
            None => op.parameter_variance(law, memory, features, &base, horizon_ns, conditional)?,
        };
        let excitation_dominant = rates.iter().sum::<f64>() > 2. * base.iter().sum::<f64>();
        let aggregate = |n: &[f64]| {
            let mut sums = [0.; 2];
            for (value, channel) in n.iter().zip(&law.parameters.channels) {
                if let Some(j) = channel.kind.trade_direction() {
                    sums[j] += value;
                }
            }
            sums
        };
        let terminal = if amend.is_some() {
            integrate(inventory_horizon_ns)?
        } else {
            std::sync::Arc::from([])
        };
        let mut ordinary_fraction = [None; 2];
        let mut ladder = Vec::new();
        let mut levels = Vec::new();
        for level in 0..law.parameters.channels.len() / 6 {
            let mut events = [EventLaw::default(), EventLaw::default()];
            let mut row = LevelForecast {
                trade_lots: [0.; 2],
                public_service: [None; 2],
                public_depth: [None; 2],
                service: [None; 2],
                release: Default::default(),
                service_coverage: [None; 2],
                external_depth: [None; 2],
            };
            for j in level * 6..level * 6 + 6 {
                let channel = &law.parameters.channels[j];
                let lots = channel.marks.mean_lots()?;
                if let Some(side) = channel.kind.trade_direction() {
                    row.trade_lots[1 - side] = active[j] * lots;
                } else if let crate::joint::hawkes::EventKind::NetDepth { bid, increase, .. } =
                    channel.kind
                {
                    events[usize::from(!bid)].depth_channels.push((j, if increase { lots } else { -lots }));
                }
            }
            if amend.is_some() {
                for s in 0..2 {
                    let (fractions, coverage) = self.level_service(&cut, level, s)?;
                    row.service_coverage[s] = coverage;

                    if let Some((per_event, ordinary, total_lots)) = fractions {
                        let j = (level * 6..level * 6 + 6)
                            .find(|&j| law.parameters.channels[j].kind.trade_direction() == Some(1 - s))
                            .ok_or("missing trade direction")?;

                        let volume = terminal[j] * per_event;
                        if !volume.is_finite() || volume < 0. {
                            return Err("invalid release volume".into());
                        }
                        row.release[s] = Some(Release {
                            channel: j,
                            lots_per_mark: per_event,
                            through_ns: inventory_horizon_ns,
                            lots: volume,
                        });
                        if entry_clock_supported[s] {
                            row.service[s] = Some(active[j] * per_event);
                        }
                        row.public_service[s] = Some(total[j] * per_event);
                        if level == 0 {
                            ordinary_fraction[s] = Some(ordinary / total_lots);
                        }
                    }
                }
            }
            levels.push(events);
            ladder.push(row);
        }
        // Contract each trade row with its own moments before reporting side totals.
        let mut contribution = [0.; 2];
        let mut gross_jump = [0.; 2];
        let mut second = [0.; 2];
        let mut support = [0.; 2];
        let mut diversity = [0.; 2];
        let mut ordinary_lots = [0.; 2];
        let mut class_adjustment_ticks = [0.; 2];
        // A latency atom at the forecast horizon already contracted
        // this exact count vector with the same impact covariance.
        let (impact_diagonal, impact_cross, side_impact) = match horizon_impact {
            Some(impact) => impact,
            None => {
                let mut counts = vec![0.; conditional.len()];
                for (j, (channel, &n)) in law.parameters.channels.iter().zip(total.iter()).enumerate() {
                    if let Some(row) = channel.kind.impact_index() {
                        counts[row] = excess(n, stationary[j], horizon_ns);
                    }
                }
                cut.variance(&counts)?
            }
        };
        let scale = weights[1] * weights[1];
        let (impact_diagonal, impact_cross) = (scale * impact_diagonal, scale * impact_cross);
        let side_impact_se_ticks = side_impact.map(|sigma| weights[1] * sigma);
        let impact_se_ticks = (impact_diagonal + impact_cross).max(0.).sqrt();
        let mut inventory_qv = amend.map(|_| 0.);
        let mut side_lag_qv = [0.; 2];
        for (j, channel) in law.parameters.channels.iter().enumerate() {
            let Some(row) = channel.kind.impact_index() else {
                continue;
            };
            let c = conditional[row];
            let k = row % 2;
            let directional = excess(total[j], stationary[j], horizon_ns);
            gross_jump[k] += total[j] * c.jump_ticks;
            contribution[k] += directional * c.jump_ticks;
            second[k] += total[j] * c.second;
            if let Some(qv) = &mut inventory_qv {
                *qv += terminal[j] * c.second;
            }
            support[k] += total[j] * c.supported_mass;
            diversity[k] += total[j] * c.distinct_time_mass;
            ordinary_lots[1 - k] += active[j] * c.ordinary_lots;
            if c.supported_mass > 0. {
                let measured = response.impacts[row].as_ref().ok_or("aligned mark lacks observed impact")?;
                class_adjustment_ticks[1 - k] += directional * (c.jump_ticks - measured.jump_ticks);
            }
            side_lag_qv[1 - k] += early[j] * c.second;
        }
        let raw = projected_price(mid, contribution);
        let forecasts = [drift.map_or(0., |d| d.change), raw - mid];
        let horizon_qv = second.iter().sum::<f64>();
        if let (Some(qv), Some(observed)) = (&mut inventory_qv, calibration.inventory_mid_qv(inventory_horizon_ns)) {
            *qv = qv.max(observed);
        }
        let total = aggregate(&total);
        if total.iter().any(|v| !v.is_finite() || *v <= 0.) {
            return Err("missing predicted trade exposure".into());
        }
        let flow_lots = [0, 1].map(|s| ladder.iter().map(|row| row.trade_lots[s]).sum::<f64>());
        if !raw.is_finite()
            || class_adjustment_ticks.iter().any(|x| !x.is_finite())
            || !impact_se_ticks.powi(2).is_finite()
            || ordinary_lots.iter().any(|n| !n.is_finite() || *n < 0.)
            || raw <= 0.
            || !lag_qv.is_finite()
            || lag_qv < 0.
            || !horizon_qv.is_finite()
            || horizon_qv < 0.
            || inventory_qv.is_some_and(|v| !v.is_finite() || v < 0.)
            || flow_lots.iter().any(|x| !x.is_finite() || *x < 0.)
        {
            return Err("invalid conditional price moments".into());
        }
        let intensity = aggregate(&rates);
        let baseline = aggregate(&base);
        let mut f = Fair {
            partial_depth: false,
            amend,
            risk: PriceRisk { weights, forecast_ticks: forecasts, ..PriceRisk::default() },
            timing,
            entry_clock_supported,
            service_ns,
            inventory_horizon_ns,
            inventory_qv,
            entry_ns,
            side_lag_ns,
            excitation_dominant,
            ladder,
            public_horizon_ns: Some(horizon_ns),
            horizon_ns,
            mid,
            raw,
            price: combined_price(mid, weights, forecasts),
            paired_windows: 0,
            effective_windows: 0.,
            uncertainty_ticks: impact_se_ticks,
            impact_se_ticks,
            mid_mse: 0.,
            price_mse: 0.,
            fair_skill: None,
            class_support: channels.map(|j| support[j] / total[j]),
            distinct_time_mass: channels.map(|j| diversity[j] / total[j]),
            ordinary_lots,
            error_rate: 0.,
            lag_qv,
            side_lag_qv,
            side_impact_se_ticks,
            downside_mse: [0.; 2],
            horizon_qv,
            intensity: channels.map(|j| intensity[j]),
            baseline: channels.map(|j| baseline[j]),
            marks: channels.map(|j| total[j]),
            jump_ticks: channels.map(|j| gross_jump[j] / total[j]),
            raw_contribution_ticks: channels.map(|j| contribution[j]),
            class_adjustment_ticks,
            jump_second_moment: channels.map(|j| {
                response.impacts.iter().skip(j).step_by(2).any(Option::is_some)
                    .then(|| second[j] / total[j])
            }),
            flow_lots,
            ordinary_fraction,
        };
        scores.apply(
            &mut f,
            parameter.map(|v| scale * v),
            weights[0].powi(2) * drift.map_or(0., |d| d.variance),
            scores.combination_variance(weights, forecasts)?,
        )?;
        if f.jump_second_moment.contains(&None) {
            // A partial signed projection still has to carry whole-book
            // risk. The paired mid return is observed over this same clock
            // and regime, including moves with no identified trade parent.
            // Never copy one direction's mark to the other or add the
            // overlapping risks twice.
            f.horizon_qv = f.horizon_qv.max(f.mid_mse);
        }
        // Identification of the flow law, whatever its share of the price.
        f.risk.unresolved_sensitivity_ticks = unresolved.sqrt();
        f.risk.impact_diagonal = impact_diagonal;
        f.risk.impact_cross = impact_cross;
        Ok((f, Integrals { operator: op, base, counts: integrals, levels }))
    }
}


fn projected_price(mid: f64, contribution: [f64; 2]) -> f64 {
    mid + contribution.iter().sum::<f64>()
}

fn combined_price(mid: f64, weights: [f64; 2], forecasts: [f64; 2]) -> f64 {
    mid + (weights[0] * forecasts[0] + weights[1] * forecasts[1])
}

#[test]
fn price_without_measured_skill_is_the_midpoint() {
    assert_eq!(combined_price(6003.5, [0.; 2], [0.7, -3.]), 6003.5);
    assert_eq!(combined_price(6003.5, [0.5, 0.], [1., -3.]), 6004.);
}
