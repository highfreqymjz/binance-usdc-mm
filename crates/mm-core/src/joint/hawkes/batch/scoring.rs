//! Joint empirical Fisher for the multi-exponential batch law.
//! Fit layout, except that the excitation block uses physical A, not sqrt(A).
use super::{ExactEvent, MarkCounts, Memory, Parameters};
use crate::joint::{numeric::sigmoid_pair, online::ProjectedNaturalGradient as Qr};

pub(in crate::joint) struct BatchScore {
    pub(super) bases: usize,
    pub(in crate::joint) final_rank: usize,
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
    // Same factor and tolerance as the covariance certificate.
    pub(in crate::joint) fn full_information(&self) -> bool {
        Qr::full_rank(&self.factor, self.gradient.len())
    }

    // Project the accepted joint Fisher onto log scales, log caps and log decays.
    // In factor coordinates the shape pullback B is diagonal on the
    // shape columns. Store B' G^+ B and the nonzero rows of P_null B.
    pub(in crate::joint) fn shape_covariance(
        &mut self, weights: usize,
    ) -> crate::Result<(Vec<Vec<f64>>, Vec<Vec<f64>>)> {
        let _timing = crate::joint::timing::SHAPE.start();
        let d = self.gradient.len();
        if self.factor.iter().any(|v| !v.is_finite()) || (0..d).any(|i| self.factor[i*d+i] < 0.) {
            return Err("invalid shape information factor".into());
        }
        let mut jac = self.jacobian.clone();
        jac.resize(2 * jac.len() + self.bases, -1.);
        let mut covariance = vec![vec![0.; jac.len()]; jac.len()];
        let basis = (!self.full_information())
            .then(|| crate::joint::online::Identified::new(&self.factor, d));
        self.final_rank = basis.as_ref().map_or(d, |b| b.rank());
        let mut null = vec![vec![0.; jac.len()]; if basis.is_some() { d } else { 0 }];
        for (i, &scale) in jac.iter().enumerate() {
            if scale == 0. { continue; }
            let mut b = vec![0.; d];
            b[weights+i] = scale;
            if let Some(basis) = &basis {
                for (row, v) in null.iter_mut().zip(basis.reject(&b)) { row[i] = v; }
                basis.apply(&mut b)?;
            } else {
                // The same full-rank factor was validated once for all columns.
                Qr::solve_validated(&self.factor, &mut b)?;
            }
            for j in 0..=i {
                let v = b[weights+j] * jac[j];
                covariance[i][j] = v;
                covariance[j][i] = v;
            }
        }
        null.retain(|row| row.iter().any(|&v| v != 0.));
        Ok((covariance, null))
    }

    pub(in crate::joint) fn new(d: usize, n: usize, bases: usize) -> Option<Self> {
        let len = d.checked_mul(d)?;
        let mut factor = Vec::new();
        factor.try_reserve_exact(len).ok()?;
        factor.resize(len, 0.);
        let coordinates = n.checked_mul(bases)?;
        Some(Self {
            bases,
            final_rank: 0,
            gradient: vec![0.; d],
            factor,
            row: vec![0.; d],
            counts: vec![0; n],
            slopes: vec![0.; n],
            age: vec![0.; coordinates],
            scale: vec![0.; coordinates],
            jacobian: vec![0.; n],
        })
    }

    /// Only observed packet score rows contribute to the Fisher factor.
    pub(in crate::joint) fn reset(&mut self, x: &[f64], support: &[(f64, f64)]) {
        self.gradient.fill(0.);
        self.factor.fill(0.);
        let d = x.len();
        for (j, &(lo, hi)) in support.iter().enumerate() {
            let i = d - 2 * support.len() + j;
            let (p, q) = sigmoid_pair(x[i]);
            let jac = (hi / lo).ln() * p * q;
            self.jacobian[j] = jac;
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
            let q = e.mark.quantity as f64;
            let s = law.channels[e.channel].mark_scale;
            for (r, &beta) in law.beta.iter().enumerate() {
                let index = e.channel * self.bases + r;
                let z = beta * (start - e.time);
                let h = beta * (q / (q + s)) * (-z).exp();
                if h != 0. { self.age[index] += z * h; }
                self.scale[index] -= h * (s / (q + s));
            }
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
        decay: &[f64],
        integral: &[f64],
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
        let constrained = self.bases * (1 + n * n);
        let y = b + constrained;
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
                for (r, &beta) in law.beta.iter().enumerate() {
                    let index = j * self.bases + r;
                    let h = memory.h[j][r];
                    let a = law.excitation[i][j][r];
                    let d = decay[r];
                    let area = integral[r];
                    let zd = if d == 0. { 0. } else { beta * dt * d };
                    let exposure = m * d - area;
                    self.row[b + self.bases + i * n * self.bases + index] = h * exposure;
                    let endpoint = (h - self.age[index]) * d - h * zd;
                    let compensator = h * (dt * d) - self.age[index] * area;
                    self.row[b + r] += a * (m * endpoint - compensator);
                    self.row[y + j] += a * self.scale[index] * self.jacobian[j] * exposure;
                }
            }
        }
        // One row for the entire packet, including the silent compensator.
        for (g, &v) in self.gradient.iter_mut().zip(&self.row) {
            *g += v;
        }
        // Factor order: weights, y, log(pool/cap), log(beta_max/beta), A.
        // The latter three blocks are constrained to the nonnegative orthant.
        for v in &mut self.row[b..b + self.bases] { *v = -*v; }
        for v in self.row.iter_mut().rev().take(n) { *v = -*v; }
        self.row[b..].rotate_left(constrained);
        Qr::rank_one(&mut self.factor, &mut self.row);
        for j in 0..n {
            for (r, &beta) in law.beta.iter().enumerate() {
                let index = j * self.bases + r;
                let d = decay[r];
                let zd = if d == 0. { 0. } else { beta * dt * d };
                self.age[index] = self.age[index] * d + memory.h[j][r] * zd;
                self.scale[index] *= d;
            }
        }
        // New marks have age zero. Apply only after scoring the left limit.
        for (&(j, lots, _), &count) in marks {
            let q = lots as f64;
            let s = law.channels[j].mark_scale;
            for (r, &beta) in law.beta.iter().enumerate() {
                self.scale[j * self.bases + r] -= beta * (q / (q + s)) * (s / (q + s)) * count as f64;
            }
        }
    }

    pub(in crate::joint) fn direction(
        &mut self,
        x: &[f64],
        max_log_cap: f64,
        max_log_beta: f64,
    ) -> Option<Vec<f64>> {
        let _timing = crate::joint::timing::DIRECTION.start();
        let n = self.jacobian.len();
        let caps = x.len() - n;
        let constrained = self.bases * (1 + n * n);
        let b = caps - n - constrained;
        if !max_log_cap.is_finite() { return None; }
        let mut delta=self.gradient.clone();
        for v in &mut delta[b..b + self.bases] { *v = -*v; }
        for v in &mut delta[caps..] { *v = -*v; }
        delta[b..].rotate_left(constrained);

        let free = b + n;
        let constrained = constrained + n;
        let distance = |j: usize| if j < n {
            max_log_cap - x[caps + j]
        } else if j < n + self.bases {
            max_log_beta - x[b + j - n]
        } else {
            x[b + j - n].powi(2)
        };
        if (0..constrained).any(|j| !distance(j).is_finite() || distance(j) < 0.) {
            return None;
        }
        let mut lower=vec![f64::NEG_INFINITY;delta.len()];
        for j in 0..constrained { lower[free+j]= -distance(j); }
        let mut groups=Vec::with_capacity(n+1);
        let k=b/n;
        let width=n*self.bases;
        for i in 0..n {
            let first=free+n+self.bases+i*width;
            groups.push((i*k..(i+1)*k).chain([free+i]).chain(first..first+width).collect());
        }
        groups.push((b..free).chain(free+n..free+n+self.bases).collect());
        delta=Qr::bounded(&self.factor,&delta,&lower,&groups).ok()?;
        delta[b..].rotate_right(constrained - n);
        for v in &mut delta[caps..] { *v = -*v; }
        for v in &mut delta[b..b + self.bases] { *v = -*v; }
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
    let mut score = BatchScore::new(13, 2, 1).unwrap();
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

#[cfg(test)]
fn empirical_axes(score: &mut BatchScore) {
    for i in 0..score.gradient.len() {
        let mut row = vec![0.; score.gradient.len()];
        row[i] = 1.;
        Qr::rank_one(&mut score.factor, &mut row);
    }
}

#[test]
fn shape_pullback_separates_unobserved_caps_from_observed_decay() {
    let mut score = BatchScore::new(5, 1, 1).unwrap();
    score.reset(&[0.; 5], &[(1., 1.)]);
    assert!(score.factor.iter().all(|&v| v == 0.));
    Qr::rank_one(&mut score.factor, &mut [0., 0., 0., 2., 0.]);
    let (cov, null) = score.shape_covariance(1).unwrap();
    assert_eq!(cov[2][2], 0.25);
    assert_eq!(cov[1][1], 0.);
    assert_eq!(null.iter().map(|v| v[1]*v[1]).sum::<f64>(), 1.);
    assert_eq!(null.iter().map(|v| v[2]*v[2]).sum::<f64>(), 0.);
}

#[test]
fn fisher_projection_respects_cap_and_excitation_boundary() {
    // One channel, one weight: [w, ln beta, sqrt A, y, log cap].
    let x = [0., 0., 0.5, 0., 0.];
    let mut score = BatchScore::new(5, 1, 1).unwrap();
    score.reset(&x, &[(2., 2.)]);
    empirical_axes(&mut score);
    score.gradient.copy_from_slice(&[1., 2., -1., 0., -0.5]);
    let delta = score.direction(&x, 0., 0.).unwrap();
    assert_eq!(delta, [1., 0., -0.25, 0., -0.5]);
    assert!(score.ascent(&delta) > 0.);
}

#[test]
fn cap_boundary_projects_correlated_weight_in_fisher_metric() {
    let x = [0.; 5];
    let mut score = BatchScore::new(5, 1, 1).unwrap();
    score.reset(&x, &[(1., 1.)]);
    empirical_axes(&mut score);
    // R couples the free intercept with log(pool/cap).
    score.factor[2] = 1.;
    score.gradient[0] = 1.;
    score.gradient[4] = 1.;
    let d = score.direction(&x, 0., 1.).unwrap();
    assert_eq!(d, [1., 0., 0., 0., 0.]);
}

#[test]
fn feasible_small_decay_step_survives_distant_upper_bound() {
    let x = [0., 0., 0., 0., 0.];
    let mut score = BatchScore::new(5, 1, 1).unwrap();
    score.reset(&x, &[(1., 1.)]);
    empirical_axes(&mut score);
    score.gradient[1] = f64::EPSILON;
    let delta = score.direction(&x, 0., 32.).unwrap();
    assert_eq!(delta[1], f64::EPSILON);
    assert!(score.ascent(&delta) > 0.);
}

#[test]
fn coupled_projection_solves_free_curvature_and_bound_kkt() {
    // In factor order R has R[0,4]=1, hence the (w,A) metric
    // is [[1,1],[1,2]]. With score (1,-1), A=0 is binding and
    // the free optimum has dw=1. Coordinate clipping would give 3.
    let x = [0.; 5];
    let mut score = BatchScore::new(5, 1, 1).unwrap();
    score.reset(&x, &[(1., 1.)]);
    empirical_axes(&mut score);
    score.factor[4] = 1.;
    score.gradient[0] = 1.;
    score.gradient[2] = -1.;
    let d = score.direction(&x, 0., 1.).unwrap();
    assert_eq!(d, [1., 0., 0., 0., 0.]);
    assert_eq!(d[0] + d[2] - score.gradient[0], 0.);
    assert!(d[0] + 2. * d[2] - score.gradient[2] >= 0.);
}

#[test]
fn direct_history_sum_checks_packet_law_gradient_and_information() {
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
    let mut score = BatchScore::new(13, 2, 1).unwrap();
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
                    // Each observed quantity has mass 1/2 in this fixture.
                    ll[i] += match i {
                        0 => (total * (rho * p + (1. - rho) * p * p) / 4.).ln(),
                        2 => (total * 2. * (1. - rho) * p * (1. - p) / 4.).ln(),
                        3 => (lambda[1] / 2.).ln(),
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
            let delta = score.direction(&internal, 5., 5.).unwrap();
            assert!(score.ascent(&delta) >= 0.);
            for j in 0..13 {
                let expected = rows.iter().map(|r| r[j]).sum::<f64>();
                assert!(score.gradient[j].is_finite() && expected.is_finite());
                worst_grad = worst_grad.max((score.gradient[j] - expected).abs());
            }
            // Compare all 169 entries of R^T R to the independent outer products.
            let order = [0, 1, 2, 3, 9, 10, 11, 12, 4, 5, 6, 7, 8];
            for (i, &a) in order.iter().enumerate() {
                // Check KKT on the analytic score. Independent finite-difference
                // checks of score and Gram below must precede multiplying by
                // the potentially large undamped parameter displacement.
                let mut residual = -score.gradient[a];
                for (j, &b) in order.iter().enumerate() {
                    let sign = if (a == 4 || a >= 11) != (b == 4 || b >= 11) { -1. } else { 1. };
                    let expected = sign * rows.iter().map(|r| r[a] * r[b]).sum::<f64>();
                    let actual = (0..13)
                        .map(|k| score.factor[k * 13 + i] * score.factor[k * 13 + j])
                        .sum::<f64>();
                    assert!(actual.is_finite() && expected.is_finite());
                    residual += sign * actual * delta[b];
                    worst_metric = worst_metric.max((actual - expected).abs());
                }
                let end = x[a] + delta[a];
                assert!(end.is_finite() && residual.is_finite());
                if (5..9).contains(&a) && end <= 1e-12 {
                    assert!(end >= -1e-12 && residual >= -1e-8);
                } else if (a == 4 || a >= 11) && end >= 5. - 1e-12 {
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
