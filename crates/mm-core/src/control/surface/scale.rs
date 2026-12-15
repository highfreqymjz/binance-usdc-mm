//! Prequential geometry for matched historical paths. A prediction is always
//! frozen at entry. Geometry and model comparison use disjoint outcome blocks,
//! never the many overlapping views of the same move as independent evidence.
use super::{BookCut, D, Expert, Sample, Surface, X, dot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{array, sync::Arc};

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub(super) struct Frozen {
    theo: f64,
    // Frozen difference between Theo and its mean-coordinate ablation.
    contribution: X,
    kernels: Option<[f64; 2]>,
    events: Option<[f64; 2]>,
    corrections: [Option<f64>; 2],
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Probe {
    xx: f64,
    xy: f64,
    comparisons: u64,
    gain: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Scale {
    through: u64,
    blocks: u64,
    mean: X,
    scatter: [X; D],
    precision: X,
    redundancy: X,
    omitted_sse: X,
    active_ablation: [u64; D],
    theo_sse: f64,
    theo_abs: f64,
    theo_bias: f64,
    last_move: Option<[f64; 2]>,
    comparisons: u64,
    kernel_sse: [f64; 2],
    probes: [Probe; 2],
}

// Incremental log-sum-exp normalization keeps the comparison on identical
// path support even when the absolute Gaussian weights underflow.
#[derive(Default)]
struct Forecast {
    nearest: f64,
    total: f64,
    sum: f64,
}
impl Forecast {
    fn add(&mut self, distance: f64, movement: f64) {
        if self.total == 0. || distance < self.nearest {
            let factor = ((distance - self.nearest).min(0.) / 2.).exp();
            self.total *= factor;
            self.sum *= factor;
            self.nearest = distance;
        }
        let mass = ((self.nearest - distance) / 2.).exp();
        self.total += mass;
        self.sum += mass * movement;
    }
}

impl Scale {
    fn adaptive(&self) -> bool {
        self.comparisons > 0 && self.kernel_sse[1] < self.kernel_sse[0]
    }

    fn measures(&self, a: &X, b: &X) -> [f64; 2] {
        let mut distance = [0.; 2];
        for i in 1..D {
            let d = (a[i] - b[i]).powi(2);
            distance[0] += d;
            distance[1] += self.precision[i] * d;
        }
        distance
    }

    pub(super) fn distance(&self, a: &X, b: &X) -> f64 {
        // Only frozen out-of-sample comparisons need both kernels.
        let mut distance = 0.;
        if self.adaptive() {
            for i in 1..D {
                distance += self.precision[i] * (a[i] - b[i]).powi(2);
            }
        } else {
            for i in 1..D {
                distance += (a[i] - b[i]).powi(2);
            }
        }
        distance
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn freeze(
        &self, x: &X, b: &BookCut, previous: &BookCut, h: u64, lag: u64, release_ns: u64,
        experts: &[Arc<Expert>; 2], samples: &imbl::Vector<Arc<Sample>>,
    ) -> Frozen {
        let w = 1. / (1. + (experts[0].loss - experts[1].loss).exp());
        let beta: X = array::from_fn(|j| w * experts[0].beta[j] + (1. - w) * experts[1].beta[j]);
        let mut pair: [Forecast; 2] = Default::default();
        let mut matched = 0;
        if self.blocks > 1 {
            for row in samples {
                if super::mismatch(row, b, h, lag, release_ns).is_some() {
                    continue;
                }
                let d = self.measures(x, &row.x);
                if d.iter().any(|v| !v.is_finite()) { continue; }
                let y = row.end.mid() - row.start.mid();
                pair[0].add(d[0], y);
                pair[1].add(d[1], y);
                matched += 1;
            }
        }
        // Research only. A visible adverse repricing or size loss is a
        // depletion observation, not an identified trade or cancellation.
        // Recovery is the existing signed landmark measurement of Flow.
        let events = (previous.at > 0 && b.at > previous.at).then(|| {
            let mut pressure = 0.;
            for (side, sign) in [(0, 1.), (1, -1.)] {
                let movement = sign * (b.price[side] - previous.price[side]) as f64;
                if movement < 0. {
                    pressure -= sign;
                } else if movement == 0. && previous.depth[side] > b.depth[side] {
                    pressure -= sign * (previous.depth[side] - b.depth[side]) as f64
                        / previous.depth[side] as f64;
                }
            }
            [pressure, b.flow_features[6]]
        });
        Frozen {
            theo: w * dot(&experts[0].beta, x) + (1. - w) * dot(&experts[1].beta, x),
            contribution: if self.blocks == 0 { [0.; D] } else {
                array::from_fn(|j| beta[j] * (x[j] - self.mean[j]))
            },
            kernels: (matched >= 2).then(|| pair.map(|v| v.sum / v.total)),
            events,
            corrections: array::from_fn(|j| {
                let p = &self.probes[j];
                (p.xx > 0.).then(|| events.map(|v| v[j] * p.xy / p.xx)).flatten()
            }),
        }
    }

    pub(super) fn learn(&mut self, row: &Sample) {
        if row.start.at < self.through { return; }
        let f = &row.frozen;
        let y = row.end.mid() - row.start.mid();
        let residual = y - f.theo;
        if !residual.is_finite() || f.contribution.iter().any(|v| !v.is_finite()) { return; }
        self.through = row.start.at.saturating_add(row.h).saturating_add(row.release_ns);
        self.blocks = self.blocks.saturating_add(1);
        self.last_move = Some([f.theo, y]);
        self.theo_sse += residual * residual;
        self.theo_abs += residual.abs();
        self.theo_bias += residual;
        if let Some(predictions) = f.kernels {
            self.comparisons = self.comparisons.saturating_add(1);
            for (sse, pred) in self.kernel_sse.iter_mut().zip(predictions) {
                *sse += (y - pred).powi(2);
            }
        }
        if let Some(events) = f.events {
            for (j, p) in self.probes.iter_mut().enumerate() {
                if let Some(delta) = f.corrections[j] {
                    p.gain += residual.powi(2) - (residual - delta).powi(2);
                    p.comparisons = p.comparisons.saturating_add(1);
                }
                p.xx += events[j].powi(2);
                p.xy += events[j] * residual;
            }
        }
        let n = self.blocks as f64;
        let delta: X = array::from_fn(|i| row.x[i] - self.mean[i]);
        for i in 1..D {
            self.mean[i] += delta[i] / n;
            // On the first observation the reference mean is unidentified.
            if f.contribution[i] != 0. {
                self.active_ablation[i] = self.active_ablation[i].saturating_add(1);
            }
            self.omitted_sse[i] += (residual + f.contribution[i]).powi(2);
            for j in 1..=i {
                self.scatter[i][j] += delta[i] * delta[j] * ((n - 1.) / n);
            }
        }
        // Distance uses normalized differences. Shrink each empirical
        // variance by one original-unit observation, and each relative
        // predictive gain by one observation of no discrimination.
        // Perfectly duplicated coordinates split their combined influence.
        for i in 1..D {
            let ss = self.scatter[i][i];
            if ss <= 0. { continue; }
            let mut redundant = 0.;
            for j in 1..D {
                if j == i || self.scatter[j][j] <= 0. { continue; }
                let cross = self.scatter[i.max(j)][i.min(j)];
                redundant += (cross.powi(2) / ss / self.scatter[j][j]).clamp(0., 1.);
            }
            self.redundancy[i] = redundant;
            let skill = if self.omitted_sse[i] > self.theo_sse {
                1. - self.theo_sse / self.omitted_sse[i]
            } else { 0. };
            let reliability = (1. + self.active_ablation[i] as f64 * skill) / n;
            self.precision[i] = reliability * n / (ss + 1.) / (1. + redundant);
        }
    }
}

impl Surface {
    pub fn scale_metrics(&self) -> Value {
        let s = &self.scale;
        let average = |v: f64, n: u64| (n > 0).then(|| v / n as f64);
        let probes = s.probes.each_ref().map(|p| json!({
            "paired_blocks": p.comparisons, "mse_gain_ticks2": average(p.gain, p.comparisons)
        }));
        json!({
            "nonoverlap_blocks": s.blocks, "through_ns": s.through,
            "last_theo_and_observed_ticks": s.last_move,
            "theo_mae_ticks": average(s.theo_abs, s.blocks),
            "theo_bias_actual_minus_forecast_ticks": average(s.theo_bias, s.blocks),
            "theo_mse_ticks2": average(s.theo_sse, s.blocks),
            "kernel_pairs": s.comparisons,
            "raw_move_mse_ticks2": average(s.kernel_sse[0], s.comparisons),
            "scaled_move_mse_ticks2": average(s.kernel_sse[1], s.comparisons),
            "using_scaled_distance": s.adaptive(),
            "nonzero_ablation_blocks": s.active_ablation,
            "variance": s.scatter.iter().enumerate().map(|(i, row)|
                average(row[i], s.blocks.saturating_sub(1))).collect::<Vec<_>>(),
            "sum_squared_correlations": s.redundancy, "candidate_precision": s.precision,
            "theo_ablation_mse_gain_ticks2": s.omitted_sse.iter().enumerate().map(|(i, loss)|
                average(loss - s.theo_sse, s.active_ablation[i])
            ).collect::<Vec<_>>(),
            "depletion_residual_probe": probes[0], "recovery_residual_probe": probes[1]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenger_needs_paired_improvement_and_constant_coordinates_are_ignored() {
        let mut scale = Scale::default();
        let mut x = [0.; D];
        x[1] = 2.;
        let baseline = [0.; D];
        scale.precision[1] = 0.25;
        assert_eq!(scale.distance(&x, &baseline), 4.);
        scale.comparisons = 1;
        scale.kernel_sse = [1., 1.];
        assert_eq!(scale.distance(&x, &baseline), 4.);
        scale.kernel_sse = [1., 0.];
        x[2] = 1e3;
        assert_eq!(scale.distance(&x, &baseline), 1.);
    }

    #[test]
    fn disjoint_labels_only_and_duplicate_features_share_mass() {
        let mut surface = Surface::default();
        for at in 1..=40 {
            let b = BookCut {
                at, price: [99, 101], depth: [2, 2],
                flow_features: [at as f64; 11], ..Default::default()
            };
            surface.observe(b, 8, 2, 8, |_, _| Some(true));
        }
        assert_eq!(surface.scale.blocks, 2);
        assert!(surface.scale.redundancy[1] >= 10.);
        assert_eq!(surface.scale.precision[1], surface.scale.precision[2]);
        assert_eq!(surface.scale.precision[0], 0.);
        assert!(surface.scale_metrics()["theo_ablation_mse_gain_ticks2"][0].is_null());
    }
}
