//! Geometry only. One online covariance update per disjoint interval.
//! No target, forecast, model selection or replay of the retained paths.
use super::{COORDINATES, D, Sample, Surface, X};
use serde::{Deserialize, Serialize};

// Exact spread matching precedes the kernel. Cross-spread correlation
// must never dilute a feature inside an already matched spread.
const SPREAD: usize = 5;
const KERNEL: [usize; D - 1] = [0, 1, 2, 3, 4, 6, 7, 8, 9];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scale {
    through: u64,
    blocks: u64,
    mean: X,
    last: Option<X>,
    changes: [u64; D],
    scatter: [X; D],
    precision: X,
}

impl Default for Scale {
    fn default() -> Self {
        Self {
            through: 0, blocks: 0, mean: [0.; D], last: None, changes: [0; D],
            scatter: [[0.; D]; D], precision: std::array::from_fn(|i| if i == SPREAD { 0. } else { 1. }),
        }
    }
}

impl Scale {
    pub(super) fn distance(&self, a: &X, b: &X) -> f64 {
        KERNEL.into_iter().map(|i| {
            let delta = a[i] - b[i];
            self.precision[i] * delta * delta
        }).sum()
    }

    pub(super) fn learn(&mut self, row: &Sample) {
        if row.start.at < self.through { return; }
        self.through = row.start.at.saturating_add(row.h).saturating_add(row.release_ns);
        self.blocks = self.blocks.saturating_add(1);
        if let Some(previous) = self.last.replace(row.x) {
            for (i, before) in previous.into_iter().enumerate() {
                self.changes[i] = self.changes[i].saturating_add(u64::from(before != row.x[i]));
            }
        }
        let n = self.blocks as f64;
        let delta: X = std::array::from_fn(|i| row.x[i] - self.mean[i]);
        for i in 0..D {
            self.mean[i] += delta[i] / n;
            for j in 0..=i {
                if i != j && (i == SPREAD || j == SPREAD) { continue; }
                self.scatter[i][j] += delta[i] * delta[j] * ((n - 1.) / n);
            }
        }
        for i in KERNEL {
            let ss = self.scatter[i][i];
            if ss <= 0. {
                // No variation in this coordinate across disjoint observations.
                // Retain unit initial precision until a variance is observable.
                self.precision[i] = if self.blocks > 1 { 0. } else { 1. };
                continue;
            }
            // A set of identical coordinates has the weight of one.
            let multiplicity = 1. + KERNEL.into_iter().filter(|&j| j != i && self.scatter[j][j] > 0.)
                .map(|j| (self.scatter[i.max(j)][i.min(j)].powi(2) / ss / self.scatter[j][j]).clamp(0., 1.))
                .sum::<f64>();
            // One unit of prior scatter in the original transformed units.
            self.precision[i] = n / (1. + ss) / multiplicity;
        }
    }
}

impl Surface {
    pub fn scale_metrics(&self) -> serde_json::Value {
        let s = &self.scale;
        let variance = (s.blocks > 1).then(|| (0..D)
            .map(|i| s.scatter[i][i] / (s.blocks - 1) as f64).collect::<Vec<_>>());
        serde_json::json!({
            "coordinates": COORDINATES, "exact_match": COORDINATES[SPREAD], "nonoverlap_blocks": s.blocks,
            "through_ns": s.through, "variance": variance,
            "change_fraction": (s.blocks > 1).then(|| s.changes.map(|v| v as f64 / (s.blocks - 1) as f64)),
            "precision": s.precision
        })
    }
}
