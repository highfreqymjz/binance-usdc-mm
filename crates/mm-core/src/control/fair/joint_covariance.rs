//! Joint empirical dispersion of simultaneously observed fitted parameters.
//! A square-root factor retains every cross term, including between targets.
//! It is distinct from conditional estimation error at a single fit.
use super::*;
use std::sync::Arc;

pub(super) type Blocks = [Vec<f64>; 7];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Joint {
    layout: Vec<Vec<(usize, i64)>>,
    lengths: [usize; 7],
    mass: f64,
    squares: f64,
    mean: Vec<f64>,
    // Row starts at its pivot. Absent pivots are exactly zero, never truncated.
    factor: Arc<std::collections::BTreeMap<usize, Vec<f64>>>,
    time: u64,
    pub(super) samples: u64,
}

fn coordinates(model: &Model, w: f64, b: f64) -> Result<Blocks> {
    let p = &model.market.parameters;
    let mut x: Blocks = Default::default();
    for (i, c) in p.channels.iter().enumerate() {
        x[0].extend_from_slice(&c.weights);
        x[0].extend(p.excitation[i].iter().flatten().copied());
        x[1].push(c.marks.mean_strength(c.mark_scale)?);
    }
    x[2].push(p.packet_mean()?);
    x[3].extend(p.channels.iter().map(|c| c.mark_scale.ln()));
    x[3].extend(p.channels.iter().map(|c| c.cap.ln()));
    x[3].extend(p.beta.iter().map(|v| v.ln()));
    x[3].push(p.book_refresh_hz);
    x[3].extend_from_slice(&p.mean_baseline);
    for row in &model
        .public_response
        .as_deref()
        .map_err(Clone::clone)?
        .classes
    {
        for c in row {
            if c.jump_weight <= 0. {
                continue;
            }
            x[4].push(c.jump_weight.ln());
            x[4].extend_from_slice(&c.tilt);
            x[4].push(c.jump_ticks);
        }
    }
    x[5].push(w);
    x[6].push(b);
    Ok(x)
}
impl Joint {
    fn layout(model: &Model) -> Result<Vec<Vec<(usize, i64)>>> {
        Ok(model
            .public_response
            .as_deref()
            .map_err(Clone::clone)?
            .classes
            .iter()
            .map(|row| row.iter().filter(|c| c.jump_weight > 0.).map(|c| (c.category, c.lower_lots)).collect())
            .collect())
    }
    pub(super) fn observe(
        &mut self,
        model: &Model,
        now: u64,
        coefficients: (f64, f64),
    ) -> Result<()> {
        let layout = Self::layout(model)?;
        let blocks = coordinates(model, coefficients.0, coefficients.1)?;
        let lengths = blocks.each_ref().map(Vec::len);
        let mut delta: Vec<_> = blocks.into_iter().flatten().collect();
        if delta.iter().any(|v| !v.is_finite()) || now < self.time {
            return Err("invalid joint parameter cut".into());
        }
        let rate = model
            .public_response
            .as_deref()
            .map_err(Clone::clone)?
            .forgetting_per_second;
        let decay = (-rate * (now - self.time) as f64 * 1e-9).exp();
        let old = self.mass * decay;
        if self.layout != layout || self.lengths != lengths || old == 0. {
            *self = Self {
                layout,
                lengths,
                mean: delta,
                mass: 1.,
                squares: 1.,
                samples: 1,
                time: now,
                ..Self::default()
            };
            return Ok(());
        }
        if now == self.time {
            return Ok(());
        }
        self.mass = old + 1.;
        self.squares = self.squares * decay * decay + 1.;
        self.samples = self.samples.saturating_add(1);
        self.time = now;
        for (x, mean) in delta.iter_mut().zip(&mut self.mean) {
            *x -= *mean;
            *mean += *x / self.mass;
            *x *= (old / self.mass).sqrt();
        }
        let rows = Arc::make_mut(&mut self.factor);
        let scale = decay.sqrt();
        for row in rows.values_mut() {
            for v in row {
                *v *= scale;
            }
        }
        for i in 0..delta.len() {
            if delta[i] == 0. {
                continue;
            }
            let Some(row) = rows.get_mut(&i) else {
                rows.insert(i, delta[i..].to_vec());
                break;
            };
            let norm = row[0].hypot(delta[i]);
            if !norm.is_finite() {
                return Err("nonfinite joint covariance factor".into());
            }
            let (c, s) = (row[0] / norm, delta[i] / norm);
            row[0] = norm;
            for (a, b) in row[1..].iter_mut().zip(&mut delta[i + 1..]) {
                (*a, *b) = (c * *a + s * *b, c * *b - s * *a);
            }
        }
        Ok(())
    }
    // Moving only calibration coefficients cannot qualify the Hawkes block.
    pub(super) fn ready(&self) -> bool {
        self.samples >= 2
            && self.mass * self.mass > self.squares
            && self
                .factor
                .first_key_value()
                .is_some_and(|(&pivot, _)| pivot < self.lengths[0])
    }
    pub(super) fn project(&self, model: &Model, g: &Blocks) -> Result<[[f64; 7]; 7]> {
        if !self.ready()
            || self.layout != Self::layout(model)?
            || self.lengths != g.each_ref().map(Vec::len)
        {
            return Err("joint parameter covariance warming or coordinates changed".into());
        }
        let df = self.mass - self.squares / self.mass;
        let mut cov = [[0.; 7]; 7];
        for (&pivot, row) in self.factor.iter() {
            let mut offset = 0;
            let mut u = [0.; 7];
            for (j, block) in g.iter().enumerate() {
                let start = pivot.max(offset);
                let end = offset + block.len();
                if start < end {
                    u[j] = row[start - pivot..end - pivot]
                        .iter()
                        .zip(&block[start - offset..])
                        .map(|(a, b)| a * b)
                        .sum::<f64>();
                }
                offset = end;
            }
            for i in 0..7 {
                for j in 0..7 {
                    cov[i][j] += u[i] * u[j] / df;
                }
            }
        }
        if cov.iter().flatten().any(|v| !v.is_finite()) {
            return Err("invalid projected covariance".into());
        }
        Ok(cov)
    }
}
