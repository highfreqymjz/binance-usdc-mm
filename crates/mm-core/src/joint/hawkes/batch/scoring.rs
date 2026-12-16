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
        independent: f64,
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
        let common = if size > 1 {
            extra * independent / total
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
                let effective = if same == Some(i) {
                    1. + extra * independent
                } else {
                    count as f64
                };
                effective / rates[i]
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
        // Do not add and subtract a potentially large gap or excitation
        // when no face binds. That loses small representable directions,
        // including a log-beta update at beta=1 with a distant upper bound.
        if !gap.is_finite() || gap < 0. {
            return None;
        }
        let violates =
            delta[free] < -gap || (0..n * n).any(|j| delta[free + 1 + j] < -x[b + 1 + j].powi(2));
        if violates {
            delta[free] += gap;
            for j in 0..n * n {
                delta[free + 1 + j] += x[b + 1 + j].powi(2);
            }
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
            projected[free] -= gap;
            for j in 0..n * n {
                projected[free + 1 + j] -= x[b + 1 + j].powi(2);
            }
            delta = projected;
        }
        delta[b..].rotate_right(1 + n * n);
        delta[b] = -delta[b];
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

#[test]
fn feasible_small_decay_step_survives_distant_upper_bound() {
    let x = [0., 0., 0., 0., 0.];
    let mut score = BatchScore::new(5, 1).unwrap();
    score.reset(&x, &[(1., 1.)]);
    score.gradient[1] = f64::EPSILON;
    let delta = score.direction(&x, &[0.5], 0., 32.).unwrap();
    assert_eq!(delta[1], f64::EPSILON);
    assert!(score.ascent(&delta) > 0.);
}

#[test]
fn coupled_projection_solves_free_curvature_and_bound_kkt() {
    // In factor order R has R[0,4]=1, hence the (w,A) metric
    // is [[1,1],[1,2]]. With score (1,-1), A=0 is binding and
    // the free optimum has dw=1. Coordinate clipping would give 3.
    let x = [0.; 5];
    let mut score = BatchScore::new(5, 1).unwrap();
    score.reset(&x, &[(1., 1.)]);
    score.factor[4] = 1.;
    score.gradient[0] = 1.;
    score.gradient[2] = -1.;
    let d = score.direction(&x, &[0.5], 0., 1.).unwrap();
    assert_eq!(d, [1., 0., 0., 0., 0.]);
    assert_eq!(d[0] + d[2] - score.gradient[0], 0.);
    assert!(d[0] + 2. * d[2] - score.gradient[2] >= 0.);
}

#[test]
fn direct_history_sum_checks_packet_law_penalty_gradient_and_information() {
    use super::{Mark, nll, prepare};
    // Independent reference: sum individual impulses, integrate their
    // exponentials analytically and enumerate both two-label packet laws.
    // No recurrence, mixture helper, QR or production likelihood in the oracle.
    let history = [
        (-0.6, 0usize, 2i64),
        (0., 1, 1),
        (0.2, 0, 1),
        (0.2, 0, 1),
        (0.9, 0, 3),
        (0.9, 1, 2),
        (1.2, 1, 1),
    ];
    let cuts = [0., 0.2, 0.6, 0.9, 1.2, 1.7];
    let events: Vec<_> = history
        .iter()
        .map(|&(time, channel, quantity)| ExactEvent {
            time,
            channel,
            mark: Mark {
                quantity,
                offset: 0,
            },
        })
        .collect();
    let batches = prepare(0., &events[2..], &cuts[1..], vec![]).unwrap();
    let support = [(1., 3.), (1., 2.)];
    let rates = [1., 1.5];
    let mut score = BatchScore::new(13, 2).unwrap();
    let mut worst_grad = 0_f64;
    let mut worst_metric = 0_f64;
    let mut worst_nll = 0_f64;
    for beta in [0.03_f64, 1.7, 25.] {
        for rho in [0., 0.4, 0.95] {
            // Physical A coordinates for the reference and score.
            let x = [
                0.35,
                -0.8,
                0.7,
                0.2,
                beta.ln(),
                0.18,
                0.11,
                0.03,
                0.21,
                -0.8,
                1.3,
                0.5,
                1.1,
            ];
            let reference = |u: &[f64; 13]| {
                let b = u[4].exp();
                let mut ll = [0.; 5];
                for (i, pair) in cuts.windows(2).enumerate() {
                    let (l, r) = (pair[0], pair[1]);
                    let mut lambda = [0.; 2];
                    for t in 0..2 {
                        let base = u[11 + t].exp() / (1. + (-u[2 * t] - 0.3 * u[2 * t + 1]).exp());
                        lambda[t] = base;
                        ll[i] -= base * (r - l);
                        for &(time, j, lots) in &history {
                            if time > l {
                                continue;
                            }
                            let scale = (3. - j as f64).powf(1. / (1. + (-u[9 + j]).exp()));
                            let strength = u[5 + 2 * t + j] * lots as f64 / (lots as f64 + scale);
                            let at_r = (-b * (r - time)).exp();
                            lambda[t] += strength * b * at_r;
                            ll[i] -= strength * ((-b * (l - time)).exp() - at_r);
                        }
                    }
                    let total = lambda[0] + lambda[1];
                    let p = lambda[0] / total;
                    // Each observed quantity has mass 1/6 in this fixture.
                    ll[i] += match i {
                        0 => (total * (rho * p + (1. - rho) * p * p) / 36.).ln(),
                        2 => (total * 2. * (1. - rho) * p * (1. - p) / 36.).ln(),
                        3 => (lambda[1] / 6.).ln(),
                        _ => 0.,
                    };
                }
                ll
            };
            let mut law = crate::joint::response::conditional_flow_tests::parameters();
            law.shared_direction = rho;
            law.beta[0] = beta;
            for i in 0..2 {
                law.channels[i]
                    .weights
                    .copy_from_slice(&x[2 * i..2 * i + 2]);
                law.channels[i].cap = x[11 + i].exp();
                law.channels[i].mark_scale = (3. - i as f64).powf(sigmoid_pair(x[9 + i]).0);
                for j in 0..2 {
                    law.excitation[i][j][0] = x[5 + i * 2 + j];
                }
            }
            score.reset(&x, &support);
            let got = nll(
                &law,
                0.,
                &[1., 0.3],
                &events[..1],
                &events[1..2],
                &batches,
                Some(&mut score),
            )
            .unwrap();
            let error = got + reference(&x).iter().sum::<f64>();
            assert!(error.is_finite());
            worst_nll = worst_nll.max(error.abs());
            let h = f64::EPSILON.cbrt();
            let mut rows = [[0.; 13]; 5];
            for j in 0..13 {
                let mut plus = x;
                let mut minus = x;
                plus[j] += h;
                minus[j] -= h;
                let a = reference(&plus);
                let b = reference(&minus);
                for t in 0..5 {
                    rows[t][j] = (a[t] - b[t]) / (2. * h);
                }
            }
            let mut internal = x;
            for a in &mut internal[5..9] {
                *a = a.sqrt();
            }
            let delta = score.direction(&internal, &rates, 0., 5.).unwrap();
            assert!(score.ascent(&delta) >= 0.);
            let mut reg = x;
            reg[9] = 0.;
            reg[10] = 0.;
            reg[11] -= 2_f64.ln();
            reg[12] -= 3_f64.ln();
            for j in 0..13 {
                let expected = rows.iter().map(|r| r[j]).sum::<f64>() - reg[j];
                assert!(score.gradient[j].is_finite() && expected.is_finite());
                worst_grad = worst_grad.max((score.gradient[j] - expected).abs());
            }
            // Compare all 169 entries of R^T R to the independent outer products.
            let order = [0, 1, 2, 3, 9, 10, 11, 12, 4, 5, 6, 7, 8];
            for (i, &a) in order.iter().enumerate() {
                // KKT residual in physical coordinates, using only the reference rows.
                let mut residual = reg[a] - rows.iter().map(|r| r[a]).sum::<f64>();
                for (j, &b) in order.iter().enumerate() {
                    let prior = if i != j {
                        0.
                    } else if a == 9 || a == 10 {
                        let p = 1. / (1. + (-x[a]).exp());
                        ((12. - a as f64).ln() * p * (1. - p)).powi(2)
                    } else {
                        1.
                    };
                    let sign = if (a == 4) != (b == 4) { -1. } else { 1. };
                    let expected = prior + sign * rows.iter().map(|r| r[a] * r[b]).sum::<f64>();
                    let actual = (0..13)
                        .map(|k| score.factor[k * 13 + i] * score.factor[k * 13 + j])
                        .sum::<f64>();
                    assert!(actual.is_finite() && expected.is_finite());
                    residual += sign * expected * delta[b];
                    worst_metric = worst_metric.max((actual - expected).abs());
                }
                let end = x[a] + delta[a];
                assert!(end.is_finite() && residual.is_finite());
                if (5..9).contains(&a) && end <= 1e-12 {
                    assert!(end >= -1e-12 && residual >= -1e-8);
                } else if a == 4 && end >= 5. - 1e-12 {
                    assert!(end <= 5. + 1e-12 && residual <= 1e-8);
                } else {
                    assert!(residual.abs() < 1e-8, "coordinate {a}, residual {residual}");
                }
            }
        }
    }
    eprintln!(
        "9 cases, max absolute errors: NLL={worst_nll:e} score={worst_grad:e} metric={worst_metric:e}"
    );
    assert!(worst_nll < 1e-12 && worst_grad < 1e-8 && worst_metric < 1e-8);
}
