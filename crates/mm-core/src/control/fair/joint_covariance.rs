//! Joint empirical dispersion of simultaneously observed fitted parameters.
//! A square-root factor retains every cross term, including between targets.
//! It is distinct from conditional estimation error at a single fit.
use super::*;
use std::sync::Arc;

// Wall time must never affect model equality, publication or replay.
#[derive(Default,Debug,Clone)]
struct UpdateTime(u64);
impl PartialEq for UpdateTime {
    fn eq(&self, _: &Self) -> bool { true }
}

pub(super) type Blocks = [Vec<f64>; 7];

/// Forecast coordinates are fixed before the return is observed. Only a
/// completed, unbroken forecast may enter the common covariance sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Frozen {
    layout: Vec<Vec<(usize, i64)>>,
    lengths: [usize; 7],
    values: Arc<Vec<f64>>,
}
impl Frozen {
    pub(super) fn capture(model: &Model, (w, b): (f64, f64)) -> Result<Self> {
        let blocks = coordinates(model, w, b)?;
        Ok(Self {
            layout: Joint::layout(model)?,
            lengths: blocks.each_ref().map(Vec::len),
            values: Arc::new(blocks.into_iter().flatten().collect()),
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Joint {
    layout: Vec<Vec<(usize, i64)>>,
    lengths: [usize; 7],
    pending_decay: f64,
    mass: f64,
    squares: f64,
    mean: Vec<f64>,
    // Row starts at its pivot. Absent pivots are exactly zero, never truncated.
    factor: Arc<std::collections::BTreeMap<usize, Vec<f64>>>,
    time: u64,
    pub(super) samples: u64,
    #[serde(skip)]
    last_update_ns: UpdateTime,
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
            .map(|row| {
                row.iter()
                    .filter(|c| c.jump_weight > 0.)
                    .map(|c| (c.category, c.lower_lots))
                    .collect()
            })
            .collect())
    }
    // Carry every intervening window's actual discount without scanning the
    // full QR factor until a new paired innovation arrives.
    pub(super) fn discount(&mut self, decay: f64) {
        self.pending_decay *= decay;
    }

    pub(super) fn resources(&self) -> (usize,usize,u128,u128,u64) {
        let d=self.mean.len() as u128;
        let bytes=self.factor.values().map(|v|v.capacity() as u128*8).sum();
        (self.mean.len(), self.factor.len(), bytes, 4*d*(d+1), self.last_update_ns.0)
    }
    pub(super) fn observe(&mut self, origin: Frozen, errors: [f64; 4], now: u64) -> Result<()> {
        let started=std::time::Instant::now();
        let result=self.update(origin,errors,now);
        self.last_update_ns.0=started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        result
    }
    fn update(&mut self, origin: Frozen, errors: [f64; 4], now: u64) -> Result<()> {
        let Frozen {
            layout,
            lengths,
            values,
        } = origin;
        let mut delta = Arc::unwrap_or_clone(values);
        delta.extend(errors);
        if delta.iter().any(|v| !v.is_finite())
            || now <= self.time
            || !(0.0..=1.0).contains(&self.pending_decay)
        {
            return Err("invalid joint forecast observation".into());
        }
        let decay = std::mem::replace(&mut self.pending_decay, 1.);
        let old = self.mass * decay;
        if self.layout != layout || self.lengths != lengths || old == 0. {
            *self = Self {
                layout,
                lengths,
                mean: delta,
                pending_decay: 1.,
                mass: 1.,
                squares: 1.,
                samples: 1,
                time: now,
                ..Self::default()
            };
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
        if scale != 1. {
        for row in rows.values_mut() {
            for v in row {
                *v *= scale;
            }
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
    // Dispersion across fits may be singular. Unchanged parameters have
    // zero between-fit variation; their within-fit uncertainty is separate.
    pub(super) fn ready(&self) -> bool {
        self.samples >= 2 && self.mass > 0. && self.mass - self.squares / self.mass > 0.
    }
    pub(super) fn compatible(&self, model: &Model) -> bool {
        let Ok(response) = model.public_response.as_deref() else {
            return false;
        };
        self.ready()
            && self.layout.len() == response.classes.len()
            && self
                .layout
                .iter()
                .zip(&response.classes)
                .all(|(keys, row)| {
                    keys.iter().copied().eq(row
                        .iter()
                        .filter(|c| c.jump_weight > 0.)
                        .map(|c| (c.category, c.lower_lots)))
                })
    }
    pub(super) fn project(&self, model: &Model, g: &Blocks) -> Result<[[f64; 11]; 11]> {
        if !self.compatible(model)
            || self.lengths != g.each_ref().map(Vec::len)
            || self.mean.len() != self.lengths.iter().sum::<usize>() + 4
        {
            return Err("joint parameter covariance warming or coordinates changed".into());
        }
        let df = self.mass - self.squares / self.mass;
        let mut cov = [[0.; 11]; 11];
        for (&pivot, row) in self.factor.iter() {
            if pivot >= self.mean.len() || row.len() != self.mean.len() - pivot {
                return Err("invalid joint covariance factor dimension".into());
            }
            let mut offset = 0;
            let mut u = [0.; 11];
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
            // Four scalar return innovations follow the parameter coordinates.
            for k in 0..4 {
                if offset + k >= pivot {
                    u[7 + k] = row[offset + k - pivot];
                }
            }
            for i in 0..11 {
                for j in 0..11 {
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

#[test]
fn singular_dispersion_does_not_require_parameter_motion() {
    let mut j = Joint {
        samples: 2,
        mass: 2.,
        squares: 2.,
        ..Joint::default()
    };
    assert!(j.ready());
    j.squares = 4.;
    assert!(!j.ready());
}
