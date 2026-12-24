//! Research only. Bid/ask consumption and up/down mid events share a
//! receive-clock packet. Fit two independent nonnegative least-squares
//! intensities by cyclic coordinate descent on the continuous-time loss
//! ∫λ²dt - 2∫λ dN. The baseline interpolates the two imbalance endpoints.
//! Freeze the first fitted short/long kernel pair until a discontinuity.
use crate::joint::response::multiply_into;

const D: usize = 10; // two baseline columns + four sources × two kernels
const N: usize = D + 1; // terminal integral

#[derive(Clone, Debug, PartialEq, Default)]
pub(super) struct Study {
    last: Option<(u64, f64, u64)>,
    beta: [f64; D],
    x: [f64; D],
    left: [f64; D],
    gram: [[f64; D]; D],
    rhs: [[f64; D]; 4],
    state: [[f64; D]; 4],
    joint: [[f64; D]; 4],
    trades: [u64; 2],
    sizes: [f64; 2],
    counts: [f64; 4],
}

fn fit(a: &mut [[f64; D]; 4], gram: &[[f64; D]; D], rhs: &[[f64; D]; 4], dim: usize) {
    for (row, target) in a.iter_mut().zip(rhs) {
        for j in 0..dim {
            if gram[j][j] <= 0. {
                continue;
            }
            let fitted: f64 = row.iter().zip(gram[j]).map(|(x, y)| x * y).sum();
            row[j] = (row[j] + (target[j] - fitted) / gram[j][j]).max(0.);
        }
    }
    // The source column norm bounds the branching spectral radius.
    for j in (2..dim).step_by(2) {
        let mass: f64 = a.iter().map(|r| r[j] + r[j + 1]).sum();
        if mass >= 1. {
            for r in &mut *a {
                for x in &mut r[j..j + 2] {
                    *x *= (1. - f64::EPSILON.sqrt()) / mass;
                }
            }
        }
    }
}

impl Study {
    pub(super) fn trade(&mut self, side: i8) {
        let n = &mut self.trades[usize::from(side > 0)];
        *n = n.saturating_add(1);
    }

    pub(super) fn observe(&mut self, now: u64, mid: f64, until: u64, z: f64, beta: &[f64]) {
        if self.last.is_some_and(|(at, _, end)| now < at || now > end) {
            *self = Self::default();
        }
        let old = self.last.replace((now, mid, until));
        let trades = std::mem::take(&mut self.trades);
        if let Some((at, before, _)) = old {
            let dt = (now - at) as f64 * 1e-9;
            let dy = mid - before;
            let events = [
                trades[0] as f64,
                trades[1] as f64,
                f64::from(dy > 0.),
                f64::from(dy < 0.),
            ];
            // The four event pairs share the fast and slow decays.
            // Evaluate the integrated products once per distinct pair.
            let class=|i:usize| if i<2 {0} else {1+i%2};
            let rates=[0.,self.beta[2],self.beta[3]];
            let decay=rates.map(|b|(-b*dt).exp());
            let area=rates.map(|u|rates.map(|v|{
                let b=u+v;
                if b==0. {dt} else {-(-b*dt).exp_m1()/b}
            }));
            for i in 0..D {
                for j in i..D {
                    self.gram[i][j]+=self.x[i]*self.x[j]*area[class(i)][class(j)];
                    self.gram[j][i]=self.gram[i][j];
                }
            }
            // Every arrival in one packet sees the same left limit.
            for j in 0..D {
                self.x[j] *= decay[class(j)];
                if dt > 0. {
                    self.left[j] = self.x[j];
                }
                for (r, n) in self.rhs.iter_mut().zip(events) {
                    r[j] += n * self.left[j];
                }
                if j >= 2 {
                    self.x[j] += self.beta[j] * events[(j - 2) / 2];
                }
            }
            for (n, e) in self.counts.iter_mut().zip(events) {
                *n += e;
            }
            self.sizes[0] += dy.max(0.);
            self.sizes[1] += (-dy).max(0.);
            fit(&mut self.state, &self.gram, &self.rhs, 2);
            fit(&mut self.joint, &self.gram, &self.rhs, D);
        } else {
            for pair in self.beta[2..].chunks_exact_mut(2) {
                pair.copy_from_slice(&[beta[0], beta[beta.len() - 1]]);
            }
        }
        self.x[0] = (1. - z) * 0.5;
        self.x[1] = (1. + z) * 0.5;
    }

    pub(super) fn predict(&self, ns: u64) -> Option<[f64; 2]> {
        if self.counts[2..].contains(&0.) {
            return None;
        }
        let marks = [
            self.sizes[0] / self.counts[2],
            -self.sizes[1] / self.counts[3],
        ];
        let dt = ns as f64 * 1e-9;
        let price = |a: &[[f64; D]; 4], j: usize| marks[0] * a[2][j] + marks[1] * a[3][j];
        let state = dt * (price(&self.state, 0) * self.x[0] + price(&self.state, 1) * self.x[1]);
        // Integrate all descendants while holding the same visible z for M1/M3.
        let mut a = [0.; N * N];
        for j in 0..D {
            a[D * N + j] = dt * price(&self.joint, j);
            for i in 2..D {
                a[i * N + j] = dt * self.beta[i] * (self.joint[(i - 2) / 2][j] - f64::from(i == j));
            }
        }
        let e = exponential(a)?;
        let joint = e[D * N..]
            .iter()
            .zip(self.x)
            .map(|(p, x)| p * x)
            .sum::<f64>();
        (state.is_finite() && joint.is_finite()).then_some([state, joint])
    }
}

fn exponential(mut a: [f64; N * N]) -> Option<[f64; N * N]> {
    let norm = a
        .chunks_exact(N)
        .map(|r| r.iter().map(|x| x.abs()).sum::<f64>())
        .fold(0., f64::max);
    if !norm.is_finite() {
        return None;
    }
    let scale = (norm.log2().ceil() + 1.).max(0.) as i32;
    for v in &mut a {
        *v *= 2f64.powi(-scale);
    }
    let mut e = [0.; N * N];
    for i in 0..N {
        e[i * N + i] = 1.;
    }
    let mut term = e;
    let mut tmp = [0.; N * N];
    for k in 1..=f64::MANTISSA_DIGITS {
        multiply_into(&a, &term, N, &mut tmp);
        let old = e;
        for j in 0..N * N {
            term[j] = tmp[j] / k as f64;
            e[j] += term[j];
        }
        if e == old {
            for _ in 0..scale {
                multiply_into(&e, &e, N, &mut tmp);
                e = tmp;
            }
            return Some(e);
        }
    }
    None
}

#[test]
fn joint_counts_price_only_moves_and_cross_excitation_once() {
    let mut s = Study::default();
    for (i, mid) in [100., 101., 100.].into_iter().enumerate() {
        s.observe(i as u64 * 1_000_000_000, mid, 3_000_000_000, 0., &[1., 2.]);
    }
    assert_eq!(s.counts, [0., 0., 1., 1.]);
    s.joint = [[0.; D]; 4];
    s.state = s.joint;
    s.x[2] = 1.;
    s.joint[2][2] = 0.5;
    let [base, joint] = s.predict(1_000_000_000).unwrap();
    assert_eq!(base, 0.);
    assert!((joint - 0.5 * (1. - (-1f64).exp())).abs() < 1e-12);
    s.observe(4_000_000_000, 102., 5_000_000_000, 0., &[1., 2.]);
    assert!(s.predict(1).is_none());
}


#[test]
fn same_time_price_event_cannot_learn_excitation_from_its_sibling() {
    let mut s = Study::default();
    s.observe(1, 100., 10, 0., &[1., 2.]);
    s.trade(1);
    s.observe(2, 100., 10, 0.5, &[1., 2.]);
    s.observe(2, 101., 10, 0.5, &[1., 2.]);
    assert_eq!(s.rhs[2][4], 0.);
    assert_eq!(s.rhs[2][0], 0.5);
    assert_eq!(s.counts, [0., 1., 1., 0.]);
}

#[test]
fn shared_decay_gram_equals_entrywise_integral() {
    let mut s=Study::default();
    let beta=[0.3,1.2,7.];
    s.observe(0,100.,2_000_000_000,0.25,&beta);
    for i in 2..D { s.x[i]=(i+1) as f64; }
    let initial=s.x;
    s.observe(250_000_000,100.,2_000_000_000,-0.1,&beta);
    for i in 0..D {
        for j in 0..D {
            let rate=s.beta[i]+s.beta[j];
            let integral=if rate==0. {0.25} else {-(-rate*0.25).exp_m1()/rate};
            assert_eq!(s.gram[i][j],initial[i]*initial[j]*integral);
        }
    }
}
