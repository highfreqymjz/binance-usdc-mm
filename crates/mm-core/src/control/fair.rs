//! One conditional public price per committed cut. Counts are marks, not packets.
use super::{model::Model, select::ControlInputs, snapshot::LocalContinuation};
use crate::Result;
mod calibration;
pub(crate) use calibration::Calibration;

/// All variances and covariances are in tick². Signed innovation components
/// are count surprises, imbalance repricing, unexplained raw price change
/// and raw minus calibrated price. Their sum is the paired final error.
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceRisk {
    /// Upper cross contribution for unidentified dependence across estimators.
    pub dependence_upper: f64,
    pub parameter: f64,
    /// Online weights and excitation, mark law, multiplicity, joint batch shape.
    pub parameter_parts: [f64; 4],
    pub impact: f64,
    pub impact_diagonal: f64,
    pub impact_cross: f64,
    pub calibration: f64,
    pub bias_variance: f64,
    pub validation_bias: f64,
    pub innovation_means: [f64; 4],
    pub innovation_covariance: [[f64; 4]; 4],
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
}

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LevelForecast {
    pub trade_lots: [f64; 2],
    pub lag_increase: [f64; 2],
    pub lag_decrease: [f64; 2],
    pub public_depth: [Option<f64>; 2],
    pub public_service: [Option<f64>; 2],
    pub service: [Option<f64>; 2],
    /// Fraction of total mark volume with identified service contributions.
    pub service_coverage: [Option<f64>; 2],
    pub projected_depth: [Option<f64>; 2],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fair {
    pub amend: Option<[bool; 2]>,
    pub risk: PriceRisk,
    pub excitation_dominant: bool,
    /// Empty for public as-of pricing. Execution requires measured command clocks.
    pub timing: Vec<Timing>,
    pub measured_entry: [bool; 2],
    pub startup: bool,
    pub service_ns: u64,
    pub entry_ns: [u64; 2],
    pub side_lag_ns: [u64; 2],
    pub ladder: Vec<LevelForecast>,
    pub lag_ns: u64,
    pub horizon_ns: u64,
    pub mid: f64,
    pub raw: f64,
    pub price: f64,
    pub bias_ticks: f64,
    pub paired_windows: u64,
    pub effective_windows: f64,
    pub weight: f64,
    pub uncertainty_ticks: f64,
    pub impact_se_ticks: f64,
    pub mid_mse: f64,
    pub raw_mse: f64,
    pub price_mse: f64,
    pub raw_skill: f64,
    pub fair_skill: f64,
    pub volatility_scale: f64,
    pub unscaled_horizon_qv: f64,
    pub class_support: [f64; 2],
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
    pub jump_second_moment: [f64; 2],
    pub flow_lots: [f64; 2],
    pub ordinary_fraction: [Option<f64>; 2],
}

/// Mix the observed joint marks within each ordinary class, then apply
/// exactly the same frozen class probabilities as conditional price impact.
fn level_service(
    model: &Model,
    features: &[f64],
    d: usize,
    s: usize,
) -> Result<(Option<(f64, f64)>, Option<f64>)> {
    let response = model.public_response.as_deref().map_err(Clone::clone)?;
    let row = 2 * d + 1 - s;
    let joint = response
        .joint_classes
        .get(row)
        .ok_or("missing joint mark classes")?;
    let classes = response.classes.get(row).ok_or("missing impact classes")?;
    let Some(law) = model.execution.service.as_ref() else {
        return Ok((None, None));
    };
    if joint
        .iter()
        .any(|c| c.ordinary_lower_lots.is_none() || c.unresolved_quantity_weight > 0.)
    {
        return Ok((None, None));
    }
    let weights: Vec<_> = classes.iter().map(|c| c.weight).collect();
    let logits: Vec<_> = classes
        .iter()
        .map(|c| c.tilt.iter().zip(features).map(|(a, b)| a * b).sum())
        .collect();
    let mut probabilities = Vec::new();
    crate::joint::online::tilted_probabilities(&weights, &logits, &mut probabilities)
        .ok_or("unidentified conditional service mix")?;
    let mut total = 0.;
    let mut ordinary = 0.;
    let mut served = 0.;
    let mut supported = 0.;
    let mut complete = true;
    let offset = if s == 0 { -(d as i64) } else { d as i64 };
    for (class, p) in classes.iter().zip(probabilities) {
        let mut mass = 0.;
        let mut volume = 0.;
        let mut normal = 0.;
        let mut allocated = 0.;
        let mut covered = 0.;
        for cell in joint
            .iter()
            .filter(|j| j.ordinary_lower_lots == Some(class.lower_lots))
        {
            if cell.aligned_marks.is_empty() {
                return Ok((None, None));
            }
            for (mark, w) in &cell.aligned_marks {
                if mark.price_offset_ticks != offset {
                    return Err("misaligned service price level".into());
                }
                let Some(n) = mark.ordinary_lots else {
                    return Ok((None, None));
                };
                let v = *w * mark.total_lots as f64;
                mass += *w;
                volume += v;
                normal += *w * n as f64;
                if n == 0 {
                    covered += v;
                    continue;
                }
                if let Some(probability) = law.public_print(s, d as i64, n as u64) {
                    allocated += *w * n as f64 * probability;
                    covered += v;
                } else {
                    complete = false;
                }
            }
        }
        if !(mass > 0.) {
            return Ok((None, None));
        }
        total += p * volume / mass;
        ordinary += p * normal / mass;
        served += p * allocated / mass;
        supported += p * covered / mass;
    }
    if !(total.is_finite() && total > 0.) {
        return Ok((None, None));
    }
    if !complete {
        return Ok((None, Some(supported / total)));
    }
    if !(0.0..=1.0).contains(&(served / total)) || !(0.0..=1.0).contains(&(ordinary / total)) {
        return Err("invalid conditional service moments".into());
    }
    Ok((
        Some((served / total, ordinary / total)),
        Some(supported / total),
    ))
}

pub(crate) fn project(i: &ControlInputs<'_>, model: &Model, c: &LocalContinuation) -> Result<Fair> {
    if i.ambiguous {
        return Err("ambiguous external depth".into());
    }
    let mid = (i.touch.bid_ticks as f64 + i.touch.ask_ticks as f64) * 0.5;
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
    let mut f = projection(
        model,
        mid,
        &i.memory,
        i.features.as_deref().ok_or("missing market features")?,
        &i.calibration,
        Some(amend),
        limit,
    )?;
    for (d, level) in f.ladder.iter_mut().enumerate() {
        for s in 0..2 {
            level.public_depth[s] = if d == 0 {
                i.displayed_touch[s]
            } else {
                i.external_ladder.get(d).and_then(|row| row[s])
            }
            .map(|v| v as f64);
            let Some(depth) = i.external_ladder.get(d).and_then(|row| row[s]) else {
                continue;
            };
            // A net fall can already include executions. Never subtract them twice.
            let ahead = depth as f64 + level.lag_increase[s] - level.lag_decrease[s];
            if !ahead.is_finite() || ahead < 0. {
                continue;
            }
            level.projected_depth[s] = Some(ahead);
        }
    }
    Ok(f)
}

pub(crate) fn projection(
    model: &Model,
    mid: f64,
    memory: &[Vec<f64>],
    features: &[f64],
    calibration: &Calibration,
    amend: Option<[bool; 2]>,
    limit: u64,
) -> Result<Fair> {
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
    let conditional = response.conditioned(features)?;
    op.numerical_check(memory, &base, &conditional)?;
    let mut timing = Vec::new();
    let mut side_lag_ns = [0; 2];
    let mut early = vec![0.; base.len()];
    let mut lag_qv = 0_f64;

    let upper = limit.min((response.maximum_seconds * 1e9) as u64);
    let lower = if amend.is_some() {
        let law = model
            .execution
            .confirmation_latency
            .as_ref()
            .ok_or("missing execution clocks")?;
        (law.clock(1).last().ok_or("missing cancel clock")?.0 * 1e9).ceil() as u64
    } else {
        0
    };
    let (horizon_ns, scores) = calibration.select(model, &base, &rates, lower, upper)?;
    let service_ns = if amend.is_some() {
        ((model.service_seconds().ok_or("missing service clock")? * 1e9).ceil() as u64).min(upper)
    } else {
        0
    };
    let public = if service_ns > 0 {
        op.conditional_marks(memory, &base, service_ns)?
    } else {
        vec![0.; base.len()]
    };
    let mut entry_ns = [0; 2];
    let mut active = vec![0.; base.len()];
    let mut measured_entry = [false; 2];
    if let Some(amend) = amend {
        let latency = model
            .execution
            .confirmation_latency
            .as_ref()
            .ok_or("missing measured command clocks")?;
        let operations = amend.map(|v| if v { 2 } else { 0 });
        for operation in 0..3 {
            if operation != 1 && !operations.contains(&operation) {
                continue;
            }
            let atoms = latency.clock(operation);
            let longest = atoms.iter().map(|a| (a.0 * 1e9).ceil() as u64).max();
            if operation != 1 && longest.is_none_or(|v| v >= horizon_ns) {
                continue;
            }
            let interval =
                service_ns.min(upper.saturating_sub(longest.ok_or("empty command clock")?));
            let mut flow = vec![0.; base.len()];
            let mass = atoms.iter().map(|a| a.1).sum::<f64>();
            if !mass.is_finite() || mass <= 0. {
                return Err(format!("missing observed operation {operation} timing"));
            }
            let mut mean_ns = 0.;
            let mut last_ns = 0;
            let mut qv = 0.;
            let mut shift = 0.;
            let mut square = 0.;
            let mut integrated = vec![0.; base.len()];
            for &(seconds, w) in atoms {
                let ns = (seconds * 1e9).ceil() as u64;
                if ns == 0 || ns >= limit {
                    return Err("command outside execution horizon".into());
                }
                let probability = w / mass;
                let counts = op.conditional_marks(memory, &base, ns)?;
                if operation != 1 {
                    let end = op.conditional_marks(memory, &base, ns + interval)?;
                    for j in 0..counts.len() {
                        let n = end[j] - counts[j];
                        if !n.is_finite() || n < 0. {
                            return Err("invalid service integral".into());
                        }
                        flow[j] += probability * n;
                    }
                }
                mean_ns += probability * ns as f64;
                last_ns = last_ns.max(ns);
                let mut change = 0.;
                for (j, n) in counts.into_iter().enumerate() {
                    integrated[j] += probability * n;
                    if let Some(row) = law.parameters.channels[j].kind.impact_index() {
                        change += n * conditional[row].jump_ticks;
                        qv += probability * n * conditional[row].second;
                    }
                }
                shift += probability * change;
                square += probability * change * change;
            }
            let shift_variance = (square - shift * shift).max(0.);
            if !shift_variance.is_finite() || !qv.is_finite() || !mean_ns.is_finite() {
                return Err("nonfinite latency moments".into());
            }
            let mean_ns = mean_ns.ceil() as u64;
            timing.push(Timing {
                source: latency.basis[operation].source,
                operation,
                mean_ns,
                last_ns,
                shift_variance,
                expected_qv: qv,
            });
            lag_qv = lag_qv.max(qv + shift_variance);

            for side in 0..2 {
                if operations[side] != operation {
                    continue;
                }
                measured_entry[side] = true;
                entry_ns[side] = interval;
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
    let lag_ns = side_lag_ns[0].max(side_lag_ns[1]);
    let total = op.conditional_marks(memory, &base, horizon_ns)?;
    if amend.is_none() {
        active.clone_from(&total);
    }
    let parameter =
        op.parameter_variance(law, memory, features, &base, horizon_ns, &conditional)?;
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
    let mut ordinary_fraction = [None; 2];
    let mut ladder = Vec::new();
    for level in 0..law.parameters.channels.len() / 6 {
        let mut row = LevelForecast {
            trade_lots: [0.; 2],
            lag_increase: [0.; 2],
            lag_decrease: [0.; 2],
            public_service: [None; 2],
            public_depth: [None; 2],
            service: [None; 2],
            service_coverage: [None; 2],
            projected_depth: [None; 2],
        };
        for j in level * 6..level * 6 + 6 {
            let channel = &law.parameters.channels[j];
            let lots = channel.marks.mean_lots()?;
            if let Some(side) = channel.kind.trade_direction() {
                row.trade_lots[1 - side] = active[j] * lots;
                if amend.is_some() {
                    row.public_service[1 - side] = Some(public[j] * lots);
                }
            } else if let crate::joint::hawkes::EventKind::NetDepth { bid, increase, .. } =
                channel.kind
            {
                let target = if increase {
                    &mut row.lag_increase
                } else {
                    &mut row.lag_decrease
                };
                target[usize::from(!bid)] = early[j] * lots;
            }
        }
        if amend.is_some() {
            for s in 0..2 {
                let (fractions, coverage) = level_service(model, features, level, s)?;
                row.service_coverage[s] = coverage;
                if fractions.is_none() {
                    row.public_service[s] = None;
                }
                if let Some((served, ordinary)) = fractions {
                    if measured_entry[s] {
                        row.service[s] = Some(row.trade_lots[s] * served);
                    }
                    row.public_service[s] = row.public_service[s].map(|v| v * served);
                    if level == 0 {
                        ordinary_fraction[s] = Some(ordinary);
                    }
                }
            }
        }
        ladder.push(row);
    }
    // Contract each trade row with its own moments before reporting side totals.
    let mut contribution = [0.; 2];
    let mut second = [0.; 2];
    let mut support = [0.; 2];
    let mut ordinary_lots = [0.; 2];
    let mut class_adjustment_ticks = [0.; 2];
    let impact_counts: Vec<_> = law
        .parameters
        .channels
        .iter()
        .zip(&total)
        .filter_map(|(c, n)| c.kind.impact_index().map(|_| *n))
        .collect();
    let (impact_diagonal, impact_cross, side_impact_se_ticks, _) =
        response.impact_variance(features, &impact_counts)?;
    let impact_se_ticks = (impact_diagonal + impact_cross).max(0.).sqrt();
    let mut side_lag_qv = [0.; 2];
    for (j, channel) in law.parameters.channels.iter().enumerate() {
        let Some(row) = channel.kind.impact_index() else {
            continue;
        };
        let c = conditional[row];
        let k = row % 2;
        contribution[k] += total[j] * c.jump_ticks;
        second[k] += total[j] * c.second;
        support[k] += total[j] * c.supported_mass;
        ordinary_lots[1 - k] += active[j] * c.ordinary_lots;
        class_adjustment_ticks[1 - k] +=
            total[j] * (c.jump_ticks - response.impacts[row].jump_ticks);
        side_lag_qv[1 - k] += early[j] * c.second;
    }
    let raw = mid + contribution.iter().sum::<f64>();
    let horizon_qv = second.iter().sum::<f64>();
    let total = aggregate(&total);
    if total.iter().any(|v| !v.is_finite() || *v <= 0.) {
        return Err("missing predicted trade exposure".into());
    }
    let flow_lots = [0, 1].map(|s| ladder.iter().map(|row| row.trade_lots[s]).sum::<f64>());
    if !raw.is_finite()
        || class_adjustment_ticks.iter().any(|x| !x.is_finite())
        || ladder.iter().any(|row| {
            row.lag_increase
                .iter()
                .chain(&row.lag_decrease)
                .any(|x| !x.is_finite() || *x < 0.)
        })
        || !impact_se_ticks.powi(2).is_finite()
        || ordinary_lots.iter().any(|n| !n.is_finite() || *n < 0.)
        || raw <= 0.
        || !lag_qv.is_finite()
        || lag_qv < 0.
        || !horizon_qv.is_finite()
        || horizon_qv < 0.
        || flow_lots.iter().any(|x| !x.is_finite() || *x < 0.)
    {
        return Err("invalid conditional price moments".into());
    }
    let mut f = Fair {
        amend,
        risk: PriceRisk::default(),
        startup: model.execution.evidence.tracked_orders == 0
            || timing
                .iter()
                .any(|t| t.source == super::model::CommandLawSource::ChannelMeasurement),
        timing,
        measured_entry,
        service_ns,
        entry_ns,
        side_lag_ns,
        excitation_dominant,
        ladder,
        lag_ns,
        horizon_ns,
        mid,
        raw,
        price: raw,
        bias_ticks: 0.,
        paired_windows: 0,
        effective_windows: 0.,
        weight: 1.,
        uncertainty_ticks: impact_se_ticks,
        impact_se_ticks,
        mid_mse: 0.,
        raw_mse: 0.,
        price_mse: 0.,
        raw_skill: 0.,
        fair_skill: 0.,
        volatility_scale: 1.,
        unscaled_horizon_qv: horizon_qv,
        class_support: channels.map(|j| support[j] / total[j]),
        ordinary_lots,
        error_rate: 0.,
        lag_qv,
        side_lag_qv,
        side_impact_se_ticks,
        downside_mse: [0.; 2],
        horizon_qv,
        intensity: channels.map(|j| aggregate(&rates)[j]),
        baseline: channels.map(|j| aggregate(&base)[j]),
        marks: channels.map(|j| total[j]),
        jump_ticks: channels.map(|j| contribution[j] / total[j]),
        raw_contribution_ticks: channels.map(|j| contribution[j]),
        class_adjustment_ticks,
        jump_second_moment: channels.map(|j| second[j] / total[j]),
        flow_lots,
        ordinary_fraction,
    };
    scores.apply(&mut f, parameter)?;
    f.risk.impact_diagonal = impact_diagonal;
    f.risk.impact_cross = impact_cross;
    Ok(f)
}
