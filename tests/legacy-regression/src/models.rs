use binance_protocol::Result;
#[derive(Clone, Debug)]
pub struct Hawkes {
    beta: Vec<f64>,
    a: Vec<Vec<Vec<f64>>>,
    h: Vec<Vec<f64>>,
    last: f64,
}
impl Hawkes {
    /// Conservative sufficient stability certificate: max row sum of integrated kernels < 1.
    pub fn new(beta: Vec<f64>, a: Vec<Vec<Vec<f64>>>) -> Result<Self> {
        let n = a.len();
        if n == 0 || beta.is_empty() || beta.iter().any(|x| !x.is_finite() || *x <= 0.) {
            return Err("invalid Hawkes dimensions".into());
        }
        for row in &a {
            if row.len() != n {
                return Err("invalid excitation matrix".into());
            }
            let mut sum = 0.;
            for kernels in row {
                if kernels.len() != beta.len() {
                    return Err("invalid kernel dimension".into());
                }
                for &v in kernels {
                    if !v.is_finite() || v < 0. {
                        return Err("invalid excitation".into());
                    }
                    sum += v
                }
            }
            if sum >= 1. {
                return Err("row-sum stability certificate failed".into());
            }
        }
        Ok(Self {
            h: vec![vec![0.; beta.len()]; n],
            beta,
            a,
            last: 0.,
        })
    }
    pub fn advance(&mut self, t: f64) -> Result<()> {
        if !t.is_finite() || t < self.last {
            return Err("invalid model time".into());
        }
        let dt = t - self.last;
        for row in &mut self.h {
            for (h, b) in row.iter_mut().zip(&self.beta) {
                *h *= (-b * dt).exp()
            }
        }
        self.last = t;
        Ok(())
    }
    pub fn observe(&mut self, t: f64, event: usize, mark: f64) -> Result<()> {
        if event >= self.h.len() || !mark.is_finite() || !(0.0..=1.0).contains(&mark) {
            return Err("invalid bounded mark".into());
        }
        self.advance(t)?;
        for (h, b) in self.h[event].iter_mut().zip(&self.beta) {
            *h += b * mark
        }
        Ok(())
    }
    pub fn rates(&self, base: &[f64]) -> Result<Vec<f64>> {
        if base.len() != self.h.len() || base.iter().any(|v| !v.is_finite() || *v < 0.) {
            return Err("invalid baseline".into());
        }
        let mut out = base.to_vec();
        for (e, row) in self.a.iter().enumerate() {
            for (j, ks) in row.iter().enumerate() {
                for (k, a) in ks.iter().enumerate() {
                    out[e] += a * self.h[j][k]
                }
            }
        }
        if out.iter().any(|x| !x.is_finite()) {
            return Err("intensity overflow".into());
        }
        Ok(out)
    }
}
/// Finite frozen CTMC reference; nonstationary Hawkes must not be passed as one fixed Q.
pub fn uniformize(
    q: &[Vec<f64>],
    initial: &[f64],
    dt: f64,
    tolerance: f64,
    budget: usize,
) -> Result<(Vec<f64>, f64)> {
    let n = q.len();
    if n == 0
        || initial.len() != n
        || !dt.is_finite()
        || dt < 0.
        || !tolerance.is_finite()
        || tolerance <= 0.
        || tolerance >= 1.
        || budget == 0
    {
        return Err("invalid CTMC input".into());
    }
    if initial.iter().any(|p| !p.is_finite() || *p < 0.)
        || (initial.iter().sum::<f64>() - 1.).abs() > tolerance
    {
        return Err("invalid initial mass".into());
    }
    let mut nu: f64 = 0.;
    for (i, row) in q.iter().enumerate() {
        if row.len() != n {
            return Err("generator dimensions".into());
        }
        for (j, &v) in row.iter().enumerate() {
            if !v.is_finite() || (i != j && v < 0.) || (i == j && v > 0.) {
                return Err("invalid generator".into());
            }
        }
        if row.iter().sum::<f64>().abs() > tolerance {
            return Err("generator row sum".into());
        }
        nu = nu.max(-row[i]);
    }
    if nu == 0. || dt == 0. {
        return Ok((initial.to_vec(), 0.));
    }
    let mu = nu * dt;
    let mut weight = (-mu).exp();
    if weight == 0. {
        return Err("subdivide CTMC interval to avoid Poisson underflow".into());
    }
    let mut state = initial.to_vec();
    let mut result = state.iter().map(|p| p * weight).collect::<Vec<_>>();
    let mut mass = weight;
    for k in 1..=budget {
        if 1. - mass <= tolerance {
            return Ok((result, (1. - mass).max(0.)));
        }
        let mut next = vec![0.; n];
        for i in 0..n {
            for (j, dest) in next.iter_mut().enumerate() {
                *dest += state[i] * (if i == j { 1. } else { 0. } + q[i][j] / nu)
            }
        }
        state = next;
        weight *= mu / k as f64;
        mass += weight;
        for (i, p) in state.iter().enumerate() {
            result[i] += weight * p
        }
    }
    if 1. - mass > tolerance {
        return Err("CTMC error budget not reached".into());
    }
    Ok((result, (1. - mass).max(0.)))
}
