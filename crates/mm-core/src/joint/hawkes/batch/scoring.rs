//! Joint empirical Fisher for the single-exponential batch law.
//! Fit layout, except that the excitation block uses physical A, not sqrt(A).
use super::{ExactEvent, MarkCounts, Memory, Parameters};
use crate::joint::{numeric::sigmoid_pair, online::ProjectedNaturalGradient as Qr};

pub(in crate::joint) struct BatchScore {
    gradient: Vec<f64>,
    factor: Vec<f64>,
    row: Vec<f64>,
    counts: Vec<usize>,
    pub(super) slopes: Vec<f64>,
    // Per source: sum of h contributions weighted by beta * age, and
    // derivative of h wrt log mark scale. Neither crosses window boundaries.
    age: Vec<f64>,
    scale: Vec<f64>,
    jacobian: Vec<f64>,
}

impl BatchScore {
    pub(in crate::joint) fn new(d: usize, n: usize) -> Option<Self> {
        let len = d.checked_mul(d)?;
        let mut factor = Vec::new();
        factor.try_reserve_exact(len).ok()?;
        factor.resize(len, 0.);
        Some(Self {
            gradient: vec![0.; d],
            factor,
            row: vec![0.; d],
            counts: vec![0; n],
            slopes: vec![0.; n],
            age: vec![0.; n],
            scale: vec![0.; n],
            jacobian: vec![0.; n],
        })
    }

    /// Reset once per law, not per window. Unit prior precision except for
    /// unpenalized scales, where unit damping in log scale is pulled back to y.
    pub(in crate::joint) fn reset(&mut self, x: &[f64], support: &[(f64, f64)]) {
        self.gradient.fill(0.);
        self.factor.fill(0.);
        let d = x.len();
        for i in 0..d {
            self.factor[i * d + i] = 1.;
        }
        for (j, &(lo, hi)) in support.iter().enumerate() {
            let i = d - 2 * support.len() + j;
            let (p, q) = sigmoid_pair(x[i]);
            let jac = (hi / lo).ln() * p * q;
            self.jacobian[j] = jac;
            // Singleton or completely saturated scales have zero score.
            // The factor puts the constrained coordinates last.
            let col = i - 1 - support.len() * support.len();
            if jac > 0. {
                self.factor[col * d + col] = jac;
            }
        }
    }

    pub(super) fn begin_window(
        &mut self,
        law: &Parameters,
        start: f64,
        warmup: &[ExactEvent],
        origin: &[ExactEvent],
    ) {
        self.age.fill(0.);
        self.scale.fill(0.);
        for e in warmup.iter().chain(origin) {
            let z = law.beta[0] * (start - e.time);
            let j = e.channel;
            let q = e.mark.quantity as f64;
            let s = law.channels[j].mark_scale;
            let h = law.beta[0] * (q / (q + s)) * (-z).exp();
            if h != 0. {
                self.age[j] += z * h;
            }
            self.scale[j] -= h * (s / (q + s));
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn observe(
        &mut self,
        law: &Parameters,
        memory: &Memory,
        features: &[f64],
        baseline: &[f64],
        dt: f64,
        marks: &MarkCounts,
        rates: &[f64],
        decay: f64,
        integral: f64,
    ) {
        self.counts.fill(0);
        for (&(i, _, _), &count) in marks {
            self.counts[i] += count;
        }
        let size = self.counts.iter().sum::<usize>();
        let extra = size.saturating_sub(1) as f64;
        let total = rates.iter().sum::<f64>();
        let same = self.counts.iter().position(|&c| size > 1 && c == size);
        let shared = super::super::packet::adjustment(
            law.shared_direction,
            size as u64,
            same.map(|i| rates[i]),
            total,
        )
        .1;
        let common = if size > 1 {
            extra * (1. - shared) / total
        } else {
            0.
        };
        let n = self.counts.len();
        let k = features.len();
        let b = n * k;
        let y = b + 1 + n * n;
        let z = law.beta[0] * dt;
        let zd = if decay == 0. { 0. } else { z * decay };
        self.row.fill(0.);
        for i in 0..n {
            let count = self.counts[i];
            let own = if count == 0 {
                0.
            } else {
                (count as f64 - extra * shared) / rates[i]
            };
            let m = own - common;
            self.row[y + n + i] = baseline[i] * (m - dt);
            for (j, &x) in features.iter().enumerate() {
                self.row[i * k + j] = self.slopes[i] * (m - dt) * x;
            }
            for j in 0..n {
                let h = memory.h[j][0];
                let a = law.excitation[i][j][0];
                let exposure = m * decay - integral;
                self.row[b + 1 + i * n + j] = h * exposure;
                // d(h D)/d log beta = (h-age)D - h z D
                // d(h I)/d log beta = h dt D - age I, I=(1-D)/beta.
                let endpoint = (h - self.age[j]) * decay - h * zd;
                let compensator = h * (dt * decay) - self.age[j] * integral;
                self.row[b] += a * (m * endpoint - compensator);
                self.row[y + j] += a * self.scale[j] * self.jacobian[j] * exposure;
            }
        }
        // One row for the entire packet, including the silent compensator.
        for (g, &v) in self.gradient.iter_mut().zip(&self.row) {
            *g += v;
        }
        // Factor order: weights, y, log caps, log(beta_max/beta), A.
        // The latter two blocks are constrained to the nonnegative orthant.
        self.row[b] = -self.row[b];
        self.row[b..].rotate_left(1 + n * n);
        Qr::rank_one(&mut self.factor, &mut self.row);
        for j in 0..n {
            self.age[j] = self.age[j] * decay + memory.h[j][0] * zd;
            self.scale[j] *= decay;
        }
        // New marks have age zero. Apply only after scoring the left limit.
        for (&(j, lots, _), &count) in marks {
            let q = lots as f64;
            let s = law.channels[j].mark_scale;
            self.scale[j] -= law.beta[0] * (q / (q + s)) * (s / (q + s)) * count as f64;
        }
    }

    pub(in crate::joint) fn direction(
        &mut self,
        x: &[f64],
        rates: &[f64],
        log_decay: f64,
        max_log_beta: f64,
    ) -> Option<Vec<f64>> {
        let n = rates.len();
        let caps = x.len() - n;
        let b = caps - n - n * n - 1;
        let g = &mut self.gradient;
        for j in 0..b {
            g[j] -= x[j];
        }
        g[b] -= x[b] - log_decay;
        for j in b + 1..caps - n {
            g[j] -= x[j].powi(2);
        }
        for i in 0..n {
            g[caps + i] -= x[caps + i] - (2. * rates[i]).ln();
        }
        let mut delta = g.clone();
        delta[b] = -delta[b];
        delta[b..].rotate_left(1 + n * n);
        Qr::solve(&self.factor, &mut delta).ok()?;
        let free = b + 2 * n;
        let gap = max_log_beta - x[b];
        delta[free] += gap;
        for j in 0..n * n {
            delta[free + 1 + j] += x[b + 1 + j].powi(2);
        }
        if delta[free..].iter().any(|&v| v < 0.) {
            let mut projected = Vec::new();
            Qr::project(
                &self.factor,
                free,
                &delta,
                &mut projected,
                &mut Vec::new(),
                &mut Vec::new(),
                &mut Vec::new(),
                &mut Vec::new(),
                &mut Vec::new(),
            )
            .ok()?;
            delta = projected;
        }
        delta[b..].rotate_right(1 + n * n);
        delta[b] = gap - delta[b];
        for j in b + 1..caps - n {
            delta[j] -= x[j].powi(2);
        }
        Some(delta)
    }

    pub(in crate::joint) fn ascent(&self, delta: &[f64]) -> f64 {
        self.gradient.iter().zip(delta).map(|(a, b)| a * b).sum()
    }
}

#[test]
fn all_packet_derivatives_match_central_differences_across_windows() {
    use super::{Mark, nll, prepare};
    let mut law = crate::joint::response::conditional_flow_tests::parameters();
    law.shared_direction = 0.4;
    law.beta[0] = 1.7;
    law.channels[0].weights = vec![0.3, -0.5];
    law.channels[1].weights = vec![-0.1, 0.7];
    law.excitation = vec![vec![vec![0.12], vec![0.04]], vec![vec![0.03], vec![0.08]]];
    let support: [(f64, f64); 2] = [(1., 3.), (1., 2.)];
    let mut x = [0.; 13];
    x[9] = 0.6;
    x[10] = -1.2;
    let scale = |j: usize, y: f64| {
        let (lo, hi) = support[j];
        lo * (hi / lo).powf(sigmoid_pair(y).0)
    };
    for j in 0..2 {
        law.channels[j].mark_scale = scale(j, x[9 + j]);
    }
    let event = |time, channel, quantity| ExactEvent {
        time,
        channel,
        mark: Mark {
            quantity,
            offset: 0,
        },
    };
    let warmup = [event(-0.75, 0, 3), event(-0.5, 1, 2)];
    let origin = [event(0., 0, 1)];
    let events = [
        event(0.5, 0, 1),
        event(0.5, 0, 1),
        event(1., 0, 2),
        event(1., 1, 1),
    ];
    let batches = prepare(
        0.,
        &events,
        &[0.25, 0.5, 1., 1.25],
        vec![(0.5, vec![1., -0.8])],
    )
    .unwrap();
    let next = prepare(5., &[event(5.5, 1, 1)], &[5.5, 6.], vec![]).unwrap();
    let value = |p: &Parameters, mut s: Option<&mut BatchScore>| {
        let first = nll(
            p,
            0.,
            &[1., 0.6],
            &warmup,
            &origin,
            &batches,
            s.as_deref_mut(),
        )
        .unwrap();
        first + nll(p, 5., &[1., 0.2], &[], &[], &next, s).unwrap()
    };
    let mut score = BatchScore::new(13, 2).unwrap();
    score.reset(&x, &support);
    let observed = value(&law, Some(&mut score));
    assert_eq!(observed, value(&law, None));
    let h = f64::EPSILON.cbrt();
    for (j, &gradient) in score.gradient.iter().enumerate() {
        let shifted = |step: f64| {
            let mut p = law.clone();
            match j {
                0..=3 => p.channels[j / 2].weights[j % 2] += step,
                4 => p.beta[0] *= step.exp(),
                5..=8 => p.excitation[(j - 5) / 2][(j - 5) % 2][0] += step,
                9..=10 => p.channels[j - 9].mark_scale = scale(j - 9, x[j] + step),
                _ => p.channels[j - 11].cap *= step.exp(),
            }
            value(&p, None)
        };
        let reference = (shifted(-h) - shifted(h)) / (2. * h);
        let tolerance = 32. * h * h * (1. + observed.abs() + reference.abs());
        assert!(
            (gradient - reference).abs() < tolerance,
            "{j}: {gradient} vs {reference}"
        );
        if matches!(j, 4 | 9 | 10) {
            assert!(reference.abs() > tolerance);
        }
    }
}

#[test]
fn fisher_projection_respects_cap_and_excitation_boundary() {
    // One channel, one weight: [w, ln beta, sqrt A, y, log cap].
    let x = [0., 0., 0.5, 0., 0.];
    let mut score = BatchScore::new(5, 1).unwrap();
    score.reset(&x, &[(2., 2.)]);
    score.gradient.copy_from_slice(&[1., 2., -1., 0., -0.5]);
    let delta = score.direction(&x, &[0.5], 0., 0.).unwrap();
    assert_eq!(delta, [1., 0., -0.25, 0., -0.5]);
    assert!(score.ascent(&delta) > 0.);
}
