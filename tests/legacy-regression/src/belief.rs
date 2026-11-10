//! Generic changepoint filtering consumes ONE joint predictive likelihood per branch.
//! It does not independently re-count Hawkes trade direction evidence.
use binance_protocol::Result;
#[derive(Debug, Clone)]
pub struct RunLength {
    pub weights: Vec<f64>,
}
impl Default for RunLength {
    fn default() -> Self {
        Self { weights: vec![1.] }
    }
}
impl RunLength {
    pub fn update(
        &mut self,
        hazard: &[f64],
        growth_log_likelihood: &[f64],
        new_run_log_likelihood: f64,
    ) -> Result<()> {
        let n = self.weights.len();
        if n == 0
            || self.weights.iter().any(|p| !p.is_finite() || *p < 0.)
            || (self.weights.iter().sum::<f64>() - 1.).abs() > 1e-12
        {
            return Err("invalid prior mass".into());
        }
        if hazard.len() != n
            || growth_log_likelihood.len() != n
            || !new_run_log_likelihood.is_finite()
            || hazard
                .iter()
                .any(|h| !h.is_finite() || !(0.0..=1.0).contains(h))
            || growth_log_likelihood.iter().any(|l| !l.is_finite())
        {
            return Err("invalid joint changepoint likelihood".into());
        }
        let cp: f64 = self.weights.iter().zip(hazard).map(|(p, h)| p * h).sum();
        let mut logs = vec![cp.ln() + new_run_log_likelihood];
        for i in 0..n {
            logs.push(self.weights[i].ln() + (-hazard[i]).ln_1p() + growth_log_likelihood[i]);
        }
        let max = logs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        if !max.is_finite() {
            return Err("impossible changepoint observation".into());
        }
        let mut weights = logs.iter().map(|l| (l - max).exp()).collect::<Vec<_>>();
        let z: f64 = weights.iter().sum();
        for p in &mut weights {
            *p /= z
        }
        self.weights = weights;
        Ok(())
    }
}
