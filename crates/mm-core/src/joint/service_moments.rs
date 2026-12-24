//! Projected marks and exact FIFO absorption for a frozen packet law.
//! A channel mean cannot be used as an integer service mark.
use super::hawkes::Parameters;
use crate::Result;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug)]
pub struct Atom {
    pub weight: f64,
    pub service: [u64; 2],
    pub price: f64,
    pub stop: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Projection {
    pub first: [f64; 3],
    pub second: [[f64; 3]; 3],
}

fn mass(weights: impl Iterator<Item = f64>) -> Result<f64> {
    let mut sum = 0.;
    for w in weights {
        if !w.is_finite() || w < 0. {
            return Err("invalid mark mass".into());
        }
        sum += w;
    }
    if !sum.is_finite() || sum <= 0. {
        return Err("missing mark mass".into());
    }
    Ok(sum)
}

/// Raw one-packet moments at a pre-jump intensity cut. Cross-label terms
/// have distinct independent-channel and common-channel contributions.
pub fn project(sizes: &[(u64, u64)], rho: f64, channels: &[(f64, &[Atom])]) -> Result<Projection> {
    let (packets, labels) = Parameters::histogram_totals(sizes)?;
    if !(0.0..=1.).contains(&rho) {
        return Err("invalid shared direction".into());
    }
    let k = labels as f64 / packets as f64;
    let pairs = sizes
        .iter()
        .map(|&(n, w)| n as f64 * (n - 1) as f64 * w as f64)
        .sum::<f64>()
        / packets as f64;
    let total = mass(channels.iter().map(|x| x.0))?;
    let mut out = Projection::default();
    for &(rate, atoms) in channels {
        if rate == 0. {
            continue;
        }
        let p = rate / total;
        let w = mass(atoms.iter().map(|a| a.weight))?;
        let mut mean = [0.; 3];
        for a in atoms {
            let x = [a.service[0] as f64, a.service[1] as f64, a.price];
            for i in 0..3 {
                let t = a.weight / w * x[i];
                mean[i] += t;
                for j in 0..3 {
                    out.second[i][j] += k * p * t * x[j];
                }
            }
        }
        for i in 0..3 {
            out.first[i] += k * p * mean[i];
            for j in 0..3 {
                out.second[i][j] += pairs * rho * p * mean[i] * mean[j];
            }
        }
    }
    for i in 0..3 {
        for j in 0..3 {
            out.second[i][j] += pairs * (1. - rho) * (out.first[i] / k) * (out.first[j] / k);
        }
    }
    if out
        .first
        .iter()
        .chain(out.second.iter().flatten())
        .any(|x| !x.is_finite())
    {
        return Err("invalid packet moment".into());
    }
    Ok(out)
}

#[derive(Default, Debug)]
pub struct Settlement {
    pub fill: [f64; 2],
    pub squared: [f64; 2],
    pub fill_price: [f64; 2],
    pub cross: f64,
    pub price: f64,
    pub price_squared: f64,
    pub probability: f64,
    pub states: usize,
    terminal: BTreeMap<[u64; 2], f64>,
}

impl Settlement {
    pub fn net_second(&self) -> f64 {
        self.squared[0] + self.squared[1] - 2. * self.cross
    }
    pub fn conditional_move(&self, side: usize) -> Option<f64> {
        let m = *self.fill.get(side)?;
        (m > 0.).then(|| self.fill_price[side] / m)
    }
    /// All amounts in tick-lots. The continuation is marked relative to
    /// terminal mid and supplied on the actual reachable inventory support.
    pub fn value(
        &self,
        edge: [f64; 2],
        initial: i64,
        costs: f64,
        mut continuation: impl FnMut(i64, [u64; 2]) -> Result<f64>,
    ) -> Result<f64> {
        let mut v = edge[0] * self.fill[0] + edge[1] * self.fill[1] + self.fill_price[0]
            - self.fill_price[1]
            - costs;
        if self.terminal.is_empty() || !self.probability.is_finite() || self.probability <= 0. {
            return Err("missing terminal law".into());
        }
        for (&f, &p) in &self.terminal {
            let q = i64::try_from(initial as i128 + f[0] as i128 - f[1] as i128)
                .map_err(|_| "inventory overflow")?;
            v += p * continuation(q, f)?;
        }
        if !v.is_finite() {
            return Err("invalid continuation".into());
        }
        Ok(v)
    }
}

/// Input atoms are whole packets with a JOINT stop and price mark. The
/// local law remains fixed to the next price move. Every nonabsorbing
/// transition increases at least one coordinate or is a self loop.
/// Eliminate self loops exactly by conditioning on leaving the state.
pub fn absorb(atoms: &[Atom], ahead: [u64; 2], size: [u64; 2]) -> Result<Settlement> {
    let cap = [
        ahead[0].checked_add(size[0]).ok_or("bid overflow")?,
        ahead[1].checked_add(size[1]).ok_or("ask overflow")?,
    ];
    Kernel::build(&[atoms], cap)?.settle(ahead, [1.; 2])
}

/// One *joint* posterior atom for the two live generations. Hidden
/// executions are still absent from the booked cash and inventory.
#[derive(Clone, Copy, Debug)]
pub struct JointRank {
    pub ahead: [u64; 2],
    pub hidden: [u64; 2],
    pub consumed: [bool; 2],
    pub probability: f64,
}

/// Four conditional rows indexed by the sides with strict service so far.
/// A single row is the independence control used in research.
pub struct Kernel {
    rows: Vec<BTreeMap<([u64; 2], bool), [f64; 3]>>,
    cap: [u64; 2],
    count: usize,
}
/// Project each exponential mode onto the two passive service rates.
/// Histories meeting at one queue cell share their conditional first moment.
pub struct ServiceDynamics {
    pub base: [f64; 2],
    pub initial: Vec<[f64; 2]>,
    pub beta: Vec<f64>,
    pub impulses: Vec<[[f64; 2]; 2]>,
}
impl ServiceDynamics {
    pub fn rates(&self, memory: &[[f64; 2]]) -> [f64; 2] {
        [0, 1].map(|i| self.base[i] + memory.iter().map(|x| x[i]).sum::<f64>())
    }
}
impl Kernel {
    pub fn evolving(
        &self,
        ahead: [u64; 2],
        law: &ServiceDynamics,
        share: [f64; 2],
    ) -> Result<Settlement> {
        self.validate(law, share)?;
        self.resolve(ahead, [0; 2], [false; 2], self.cap, share, Some(law))
    }
    fn validate(&self, law: &ServiceDynamics, share: [f64; 2]) -> Result<()> {
        if law.initial.len() != law.beta.len()
            || law.impulses.len() != law.beta.len()
            || law
                .beta
                .iter()
                .chain(&share)
                .any(|x| !x.is_finite() || *x <= 0.)
            || law
                .base
                .iter()
                .chain(law.initial.iter().flatten())
                .chain(law.impulses.iter().flatten().flatten())
                .any(|x| !x.is_finite() || *x < 0.)
        {
            return Err("invalid service dynamics".into());
        }
        Ok(())
    }

    pub fn build(laws: &[&[Atom]], cap: [u64; 2]) -> Result<Self> {
        if !matches!(laws.len(), 1 | 4) {
            return Err("missing conditional support".into());
        }
        let mut rows = Vec::new();
        let mut count = 0;
        for &atoms in laws {
            count += atoms.len();
            mass(atoms.iter().map(|a| a.weight))?;
            if !atoms.iter().any(|a| a.stop && a.weight > 0.)
                || atoms
                    .iter()
                    .any(|a| !a.price.is_finite() || (!a.stop && a.price != 0.))
            {
                return Err("missing or inconsistent stopping law".into());
            }
            // Merge only identical economic transitions. Retain the two price
            // moments separately, including variance within a saturated cell.
            let mut cells = BTreeMap::<([u64; 2], bool), [f64; 3]>::new();
            for a in atoms.iter().filter(|x| x.weight > 0.) {
                let delta = [0, 1].map(|s| a.service[s].min(cap[s]));
                if !a.stop && delta == [0; 2] {
                    continue;
                }
                let x = cells.entry((delta, a.stop)).or_default();
                x[0] += a.weight;
                x[1] += a.weight * a.price;
                x[2] += a.weight * a.price * a.price;
            }
            rows.push(cells);
        }
        Ok(Self { rows, cap, count })
    }
    pub fn settle(&self, ahead: [u64; 2], tilt: [f64; 2]) -> Result<Settlement> {
        self.resolve(ahead, [0; 2], [false; 2], self.cap, tilt, None)
    }

    /// Integrate before valuation. A gap or an impossible atom is not a
    /// reason to discard mass and renormalize the other ranks.
    pub fn posterior(
        &self,
        ranks: &[JointRank],
        remaining: [u64; 2],
        tilt: [f64; 2],
    ) -> Result<Settlement> {
        self.integrate(ranks, remaining, tilt, None)
    }
    pub fn evolving_posterior(
        &self,
        ranks: &[JointRank],
        remaining: [u64; 2],
        share: [f64; 2],
        law: &ServiceDynamics,
    ) -> Result<Settlement> {
        self.validate(law, share)?;
        self.integrate(ranks, remaining, share, Some(law))
    }
    fn integrate(
        &self,
        ranks: &[JointRank],
        remaining: [u64; 2],
        tilt: [f64; 2],
        dynamics: Option<&ServiceDynamics>,
    ) -> Result<Settlement> {
        let total = mass(ranks.iter().map(|r| r.probability))?;
        if (total - 1.).abs() > f64::EPSILON * ranks.len() as f64 {
            return Err("incomplete joint posterior".into());
        }
        let mut sum = Settlement::default();
        for r in ranks {
            let mut cap = [0; 2];
            for s in 0..2 {
                if r.hidden[s] > 0 && (r.ahead[s] > 0 || !r.consumed[s]) {
                    return Err("impossible hidden FIFO execution".into());
                }
                let n = remaining[s]
                    .checked_sub(r.hidden[s])
                    .ok_or("generation overfill")?;
                // Even a completed side can change the price law.
                cap[s] = r.ahead[s].checked_add(n).ok_or("rank overflow")?.max(1);
                if cap[s] > self.cap[s] {
                    return Err("unsupported queue tail".into());
                }
            }
            if r.probability == 0. {
                continue;
            }
            let effective = [0, 1].map(|s| {
                if remaining[s] == r.hidden[s] {
                    cap[s]
                } else {
                    r.ahead[s]
                }
            });
            let x = self.resolve(effective, r.hidden, r.consumed, cap, tilt, dynamics)?;
            let w = r.probability;
            for s in 0..2 {
                sum.fill[s] += w * x.fill[s];
                sum.squared[s] += w * x.squared[s];
                sum.fill_price[s] += w * x.fill_price[s];
            }
            for (fills, p) in x.terminal {
                *sum.terminal.entry(fills).or_default() += w * p;
            }
            sum.cross += w * x.cross;
            sum.price += w * x.price;
            sum.price_squared += w * x.price_squared;
            sum.probability += w * x.probability;
            sum.states = sum
                .states
                .checked_add(x.states)
                .ok_or("posterior state overflow")?;
        }
        Ok(sum)
    }
    fn resolve(
        &self,
        ahead: [u64; 2],
        hidden: [u64; 2],
        consumed: [bool; 2],
        cap: [u64; 2],
        weights: [f64; 2],
        dynamics: Option<&ServiceDynamics>,
    ) -> Result<Settlement> {
        if (0..2).any(|s| ahead[s] > cap[s] || !weights[s].is_finite() || weights[s] < 0.) {
            return Err("unsupported rank or rate".into());
        }
        let mut out = Settlement::default();
        let mut pending = BTreeMap::from([(
            [0u64; 2],
            (1f64, dynamics.map_or_else(Vec::new, |l| l.initial.clone())),
        )]);
        while let Some((state, (prob, mut mem))) = pending.pop_first() {
            for x in mem.iter_mut().flatten() {
                *x /= prob;
            }
            let mut intensity = 0.;
            let tilt = if let Some(law) = dynamics {
                let r = law.rates(&mem);
                intensity = r[0] + r[1];
                if !intensity.is_finite() || intensity <= 0. {
                    return Err("missing path intensity".into());
                }
                [0, 1].map(|i| r[i] / intensity / weights[i])
            } else {
                weights
            };
            let scale = |d: [u64; 2], stop: bool| match (stop, d[0] > 0, d[1] > 0) {
                (false, true, false) => tilt[0],
                (false, false, true) => tilt[1],
                _ => 1.,
            };

            out.states += 1;
            let mask = usize::from(consumed[0] || state[0] > 0)
                + 2 * usize::from(consumed[1] || state[1] > 0);
            let cells = &self.rows[if self.rows.len() == 1 { 0 } else { mask }];
            let next =
                |delta: [u64; 2]| [0, 1].map(|s| state[s].saturating_add(delta[s]).min(cap[s]));
            let leaving = mass(cells.iter().filter_map(|(&(delta, stop), x)| {
                (stop || next(delta) != state).then_some(x[0] * scale(delta, stop))
            }))?;
            // Local exponential race. Sum all saturated repeats analytically
            // before exiting this cell, including their excitation impulses.
            if let Some(law) = dynamics {
                let mut repeat = [0.; 2];
                let mut marks = 0.;
                for (&(delta, stop), v) in cells {
                    if stop {
                        continue;
                    }
                    let w = v[0] * scale(delta, false);
                    for i in 0..2 {
                        if delta[i] > 0 {
                            marks += w;
                            if next(delta) == state {
                                repeat[i] += w;
                            }
                        }
                    }
                }
                for (k, h) in mem.iter_mut().enumerate() {
                    for i in 0..2 {
                        h[i] = (leaving * h[i]
                            + repeat[0] * law.impulses[k][0][i]
                            + repeat[1] * law.impulses[k][1][i])
                            / (leaving + law.beta[k] * marks / intensity);
                    }
                }
            }
            for (&(delta, stop), &[w, m, d]) in cells {
                let y = next(delta);
                if !stop && y == state {
                    continue;
                }
                let p = prob * (w * scale(delta, stop) / leaving);
                if p == 0. {
                    continue;
                }
                if !stop {
                    let (mass, acc) = pending
                        .entry(y)
                        .or_insert_with(|| (0., vec![[0.; 2]; mem.len()]));
                    *mass += p;
                    if let Some(law) = dynamics {
                        for (k, h) in acc.iter_mut().enumerate() {
                            for i in 0..2 {
                                let mut v = mem[k][i];
                                for j in 0..2 {
                                    if delta[j] > 0 {
                                        v += law.impulses[k][j][i];
                                    }
                                }
                                h[i] += p * v;
                            }
                        }
                    }
                    continue;
                }
                let fills = [0, 1].map(|s| hidden[s] + y[s].saturating_sub(ahead[s]));
                *out.terminal.entry(fills).or_default() += p;
                let f = fills.map(|v| v as f64);
                out.probability += p;
                out.price += prob * (m / leaving);
                out.price_squared += prob * (d / leaving);
                out.cross += p * f[0] * f[1];
                for s in 0..2 {
                    out.fill[s] += p * f[s];
                    out.squared[s] += p * f[s] * f[s];
                    out.fill_price[s] += prob * (m / leaving) * f[s];
                }
            }
        }
        if !(out.price_squared.is_finite() && out.probability > 0.)
            || (out.probability - 1.).abs()
                > f64::EPSILON * (out.states as f64) * (self.count as f64)
        {
            return Err("unresolved absorption mass".into());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn atom(service: [u64; 2], price: f64, stop: bool) -> Atom {
        Atom {
            weight: 1.,
            service,
            price,
            stop,
        }
    }
    #[test]
    fn packet_pairs_never_split_a_shared_channel() {
        let a = [atom([1, 0], -1., true)];
        let b = [atom([0, 1], 1., true)];
        let law = [(1., a.as_slice()), (1., b.as_slice())];
        let independent = project(&[(2, 1)], 0., &law).unwrap();
        let shared = project(&[(2, 1)], 1., &law).unwrap();
        assert_eq!(independent.first, shared.first);
        assert_eq!(independent.second[0][1], 0.5);
        assert_eq!(shared.second[0][1], 0.);
        assert_eq!(shared.second[2][2], 4.);
        assert_eq!(independent.second[2][2], 2.);
    }
    #[test]
    fn geometric_service_absorbs_without_a_time_grid() {
        let a = absorb(
            &[atom([1, 0], 0., false), atom([0, 0], -2., true)],
            [1, 0],
            [2, 1],
        )
        .unwrap();
        assert_eq!(a.fill, [0.375, 0.]);
        assert_eq!(a.squared, [0.625, 0.]);
        assert_eq!(a.fill_price, [-0.75, 0.]);
        assert_eq!(a.conditional_move(1), None);
        assert_eq!(
            a.value([2., 0.], 0, 0., |q, _| Ok(-(q as f64).powi(2)))
                .unwrap(),
            -0.625
        );
    }
    #[test]
    fn equal_first_two_moments_do_not_identify_fifo() {
        let law = |w: [f64; 4]| {
            w.into_iter()
                .enumerate()
                .map(|(i, weight)| Atom {
                    weight,
                    ..atom([i as u64, 0], 0., true)
                })
                .collect::<Vec<_>>()
        };
        let a = law([1., 0., 3., 0.]);
        let b = law([0., 3., 0., 1.]);
        let raw = |x: &[Atom]| project(&[(1, 1)], 0., &[(1., x)]).unwrap();
        assert_eq!(raw(&a).first, raw(&b).first);
        assert_eq!(raw(&a).second, raw(&b).second);
        assert_eq!(absorb(&a, [2, 0], [1, 0]).unwrap().fill[0], 0.);
        assert_eq!(absorb(&b, [2, 0], [1, 0]).unwrap().fill[0], 0.25);
    }
    #[test]
    fn simultaneous_fill_cancels_net_risk() {
        let a = absorb(&[atom([2, 2], 3., true)], [0, 0], [2, 2]).unwrap();
        assert_eq!(a.cross, 4.);
        assert_eq!(a.net_second(), 0.);
        assert!(absorb(&[atom([0, 0], 0., false)], [0, 0], [1, 1]).is_err());
    }
}

/// Frozen affine generator, in homogeneous coordinates (last component one).
/// Each noise term supplies the rate functional and a jump loading; include
/// mark probability in the rate. The generator already includes jump drift.
pub struct AffineProjection<'a> {
    pub drift: &'a [Vec<f64>],
    pub outputs: [usize; 3],
    pub noise: &'a [(Vec<f64>, Vec<f64>)],
}

#[derive(Debug)]
pub struct Forecast {
    pub mean: [f64; 3],
    pub covariance: [[f64; 3]; 3],
}

impl AffineProjection<'_> {
    /// R_k=P(Ah)^k/k!, m_k=(Ah)^k x/k!. Integrate every product
    /// (1-t)^(i+j) t^k with its beta integral, no sampling horizon grid.
    pub fn at(&self, initial: &[f64], h: f64) -> Result<Forecast> {
        let n = initial.len();
        if initial.last() != Some(&1.)
            || self.drift.len() != n
            || self.outputs.iter().any(|&i| i >= n - 1)
            || !h.is_finite()
            || h < 0.
            || !initial.iter().all(|x| x.is_finite())
            || self
                .drift
                .iter()
                .any(|r| r.len() != n || r.iter().any(|x| !x.is_finite()))
            || self.drift[n - 1].iter().any(|&x| x != 0.)
            || self.noise.iter().any(|(rate, j)| {
                rate.len() != n
                    || j.len() != n
                    || j[n - 1] != 0.
                    || rate.iter().chain(j).any(|v| !v.is_finite())
            })
        {
            return Err("invalid affine generator".into());
        }
        let dot = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>();
        let norm = self
            .drift
            .iter()
            .map(|r| r.iter().map(|x| x.abs()).sum::<f64>())
            .fold(0., f64::max)
            * h;
        // Only accept the direct expansion where roundoff amplification
        // remains below the square-root precision budget.
        if !norm.is_finite() || norm.exp() * f64::EPSILON > f64::EPSILON.sqrt() {
            return Err("uncertified projected series".into());
        }
        let mut m = vec![initial.to_vec()];
        let mut r = vec![self.outputs.map(|i| {
            let mut row = vec![0.; n];
            row[i] = 1.;
            row
        })];
        let mut bound = 1.;
        loop {
            let k = m.len() as f64;
            bound *= norm / k;
            let ratio = norm / (k + 1.);
            if ratio < 1. && bound / (1. - ratio) <= f64::EPSILON {
                break;
            }
            let last = m.last().unwrap();
            let next = self
                .drift
                .iter()
                .map(|a| dot(a, last) * (h / k))
                .collect::<Vec<_>>();
            m.push(next);
            let prev = r.last().unwrap();
            let next = std::array::from_fn(|s| {
                let mut row = vec![0.; n];
                for (&x, a) in prev[s].iter().zip(self.drift) {
                    if x != 0. {
                        for (y, b) in row.iter_mut().zip(a) {
                            *y += x * b * (h / k);
                        }
                    }
                }
                row
            });
            r.push(next);
        }
        let mean = self.outputs.map(|i| m.iter().map(|x| x[i]).sum::<f64>());
        let mut covariance = [[0.; 3]; 3];
        for (rate, jump) in self.noise {
            let lambda = m.iter().map(|x| dot(x, rate)).collect::<Vec<_>>();
            if lambda[0] < 0. || lambda.iter().sum::<f64>() < 0. {
                return Err("negative rate".into());
            }
            let response = r
                .iter()
                .map(|a| a.each_ref().map(|row| dot(row, jump)))
                .collect::<Vec<_>>();
            let integral = (0..2 * r.len() - 1)
                .map(|d| {
                    let mut b = h / (d + 1) as f64;
                    let mut total = 0.;
                    for (k, v) in lambda.iter().enumerate() {
                        total += b * v;
                        b *= (k + 1) as f64 / (d + k + 2) as f64;
                    }
                    total
                })
                .collect::<Vec<_>>();
            for (i, a) in response.iter().enumerate() {
                for (j, b) in response.iter().enumerate() {
                    for s in 0..3 {
                        for t in 0..=s {
                            covariance[s][t] += a[s] * b[t] * integral[i + j];
                        }
                    }
                }
            }
        }
        for s in 0..3 {
            if covariance[s][s] < 0. {
                return Err("negative variance".into());
            }
            for t in 0..s {
                covariance[t][s] = covariance[s][t];
            }
        }
        if mean
            .iter()
            .chain(covariance.iter().flatten())
            .any(|v| !v.is_finite())
        {
            return Err("nonfinite projection".into());
        }
        Ok(Forecast { mean, covariance })
    }
}

#[test]
fn projected_hawkes_matches_closed_form_birth_process() {
    // dN has intensity 1+N, N(0)=0. Second coordinate is -2N.
    let a = [
        vec![1., 0., 0., 1.],
        vec![-2., 0., 0., -2.],
        vec![0.; 4],
        vec![0.; 4],
    ];
    let d = [(vec![1., 0., 0., 1.], vec![1., -2., 0., 0.])];
    let law = AffineProjection {
        drift: &a,
        outputs: [0, 1, 2],
        noise: &d,
    };
    let f = law.at(&[0., 0., 0., 1.], 2_f64.ln()).unwrap();
    assert!((f.mean[0] - 1.).abs() < 1e-13);
    assert!((f.covariance[0][0] - 2.).abs() < 1e-13);
    assert!((f.covariance[0][1] + 4.).abs() < 1e-13);
    assert!((f.covariance[1][1] - 8.).abs() < 1e-13);
}

#[test]
fn saturated_service_must_preserve_within_cell_price_variance() {
    let a = [1, 10].map(|n| Atom {
        weight: 1.,
        service: [n, 0],
        price: if n == 1 { -2. } else { 2. },
        stop: true,
    });
    let f = absorb(&a, [0; 2], [1; 2]).unwrap();
    assert_eq!(f.price_squared, 4.);
    assert_eq!(f.fill_price, [0.; 2]);
    assert_eq!(f.fill, [1., 0.]);
}

#[test]
#[ignore = "requires public packet audit"]
fn public_packet_audit() {
    use std::io::BufRead;
    let file = std::fs::File::open(std::env::var_os("ETH_PACKETS").unwrap()).unwrap();
    let mut atoms = Vec::new();
    for line in std::io::BufReader::new(file).lines() {
        let row = line.unwrap();
        let x = row
            .split_whitespace()
            .map(|s| s.parse::<i64>().unwrap())
            .collect::<Vec<_>>();
        atoms.push(Atom {
            service: [x[0].try_into().unwrap(), x[1].try_into().unwrap()],
            price: x[2] as f64 / 2.,
            stop: x[3] == 1,
            weight: x[4] as f64,
        });
    }
    let start = std::time::Instant::now();
    let size = std::env::var("ETH_MIN_LOTS")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let f = absorb(&atoms, [0; 2], [size; 2]).unwrap();
    eprintln!(
        "front diagnostic atoms={} size={} elapsed={:?} {f:?}",
        atoms.len(),
        size,
        start.elapsed()
    );
    assert!(f.net_second() >= 0.);
}

#[test]
fn state_dependent_price_preserves_selection_at_zero_mean() {
    let service = Atom {
        weight: 1.,
        service: [1, 0],
        price: 0.,
        stop: false,
    };
    let up = Atom {
        weight: 1.,
        service: [0, 0],
        price: 1.,
        stop: true,
    };
    let down = Atom { price: -1., ..up };
    let k = Kernel::build(&[&[service, up], &[down], &[up], &[down]], [1; 2]).unwrap();
    let f = k.settle([0; 2], [1.; 2]).unwrap();
    assert_eq!(f.price, 0.);
    assert_eq!(f.fill_price, [-0.5, 0.]);
    assert_eq!(f.conditional_move(0), Some(-1.));
    assert_eq!(f.value([0.5; 2], 0, 0., |_, _| Ok(0.)).unwrap(), -0.25);
    let g = k.settle([0; 2], [3., 1.]).unwrap();
    assert_eq!(g.fill[0], 0.75);
    assert_eq!(g.price, -0.5);
    assert!(Kernel::build(&[&[service, up], &[], &[up], &[down]], [1; 2]).is_err());
}

#[test]
fn hidden_fills_and_ranks_use_the_same_generation() {
    let stop = Atom {
        weight: 1.,
        service: [2, 1],
        price: 1.,
        stop: true,
    };
    let k = Kernel::build(&[&[stop]], [5, 3]).unwrap();
    let first = JointRank {
        ahead: [0, 2],
        hidden: [2, 0],
        consumed: [true, false],
        probability: 0.5,
    };
    let second = JointRank {
        ahead: [3, 0],
        hidden: [0, 1],
        consumed: [false, true],
        probability: 0.5,
    };
    let f = k.posterior(&[first, second], [2, 1], [1.; 2]).unwrap();
    assert_eq!(f.fill, [1., 0.5]);
    assert_eq!(f.squared, [2., 0.5]);
    assert_eq!(f.cross, 0.);
    assert_eq!(f.fill_price, [1., 0.5]);
    assert!(k.posterior(&[first], [2, 1], [1.; 2]).is_err());
    assert!(k.posterior(&[first, second], [1, 1], [1.; 2]).is_err());
    assert!(k
        .posterior(
            &[
                JointRank {
                    ahead: [1, 2],
                    ..first
                },
                second
            ],
            [2, 1],
            [1.; 2]
        )
        .is_err());
}

#[test]
fn impulse_changes_continuation_but_not_first_service() {
    let stop = Atom {
        weight: 1.,
        service: [0, 0],
        price: 0.,
        stop: true,
    };
    let take = Atom {
        service: [1, 0],
        stop: false,
        ..stop
    };
    let kernel = Kernel::build(&[&[stop, take]], [2, 1]).unwrap();
    let mut law = ServiceDynamics {
        base: [1., 1.],
        initial: vec![[0.; 2]],
        beta: vec![1.],
        impulses: vec![[[0.; 2]; 2]],
    };
    let frozen = kernel.settle([0; 2], [1.; 2]).unwrap();
    let plain = kernel.evolving([0; 2], &law, [0.5; 2]).unwrap();
    assert_eq!(plain.fill, frozen.fill);
    law.impulses[0][0][0] = 0.5;
    let active = kernel.evolving([0; 2], &law, [0.5; 2]).unwrap();
    // P(first)=1/2, conditional odds of second are 6:5.
    assert!((active.fill[0] - (0.5 + 3. / 11.)).abs() < f64::EPSILON);
    assert!((active.squared[0] - (0.5 + 9. / 11.)).abs() < 2. * f64::EPSILON);
    law.beta.clear();
    assert!(kernel.evolving([0; 2], &law, [0.5; 2]).is_err());
}

#[test]
fn seven_moments_do_not_identify_inventory_tail() {
    let event = |n, w| Atom {
        service: [n, 0],
        weight: w,
        stop: true,
        price: 0.,
    };
    let law = ServiceDynamics {
        base: [1.; 2],
        initial: vec![],
        impulses: vec![],
        beta: vec![],
    };
    let rank = JointRank {
        ahead: [0; 2],
        hidden: [0; 2],
        consumed: [false; 2],
        probability: 1.,
    };
    let settle = |events: &[Atom]| {
        Kernel::build(&[events], [3, 1])
            .unwrap()
            .evolving_posterior(&[rank], [3, 1], [0.5; 2], &law)
            .unwrap()
    };
    let a = settle(&[event(0, 1.), event(2, 1.)]);
    let b = settle(&[event(0, 2.), event(1, 3.), event(3, 1.)]);
    assert_eq!(
        (a.fill, a.squared, a.fill_price, a.cross),
        (b.fill, b.squared, b.fill_price, b.cross)
    );
    let tail = |q: i64, _| Ok(-(q - 2).max(0) as f64);
    assert_eq!(a.value([0.; 2], 0, 0., tail).unwrap(), 0.);
    assert_eq!(b.value([0.; 2], 0, 0., tail).unwrap(), -1. / 6.);
    assert!(b
        .value([0.; 2], 0, 0., |q, _| if q == 3 {
            Err("unknown tail".into())
        } else {
            Ok(0.)
        })
        .is_err());
    assert!(b.value([0.; 2], i64::MAX, 0., tail).is_err());
}
