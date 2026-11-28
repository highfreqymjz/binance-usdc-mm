use super::{qvi, Result};
use crate::joint::numeric::nonnegative_product_upper;

/// Birth-process stage probabilities on a single interval. Only the scalar
/// clock is uniformized at its largest rate. Increasing that rate replays
/// scalar probabilities, never physical transitions.
#[derive(Default)]
pub(super) struct BirthClock {
    rates: Vec<f64>,
    poisson: Vec<f64>,
    tails: Vec<f64>,
    stage: Vec<f64>,
    maximum: f64,
    integrated_rate_product: f64,
}

impl BirthClock {
    /// Return the endpoint weight, integrated occupation and departure bound.
    /// Integrating the first n+1 jump densities with survival bounded by
    /// one gives h^(n+1) prod(rate_i)/(n+1)! for the departure bound.
    pub(super) fn stage_weights(&mut self, rate: f64, duration: f64) -> Result<(f64, f64, f64)> {
        let (endpoint, departed) = self.weights(rate, duration)?;
        let occupation = if self.rates.len() == 1 && rate * duration == 0.0 {
            duration
        } else {
            departed / rate
        };
        Ok((endpoint, occupation, self.integrated_rate_product.min(1.0)))
    }

    /// P(N(t)=n), P(N(t)>n) for stage n. Dividing the second by the
    /// stage rate gives its integrated occupation up to t.
    fn weights(&mut self, rate: f64, duration: f64) -> Result<(f64, f64)> {
        qvi::check_decision_cancellation()?;
        if !rate.is_finite() || rate <= 0.0 {
            return Err("invalid birth clock stage rate".into());
        }
        let maximum = rate.max(self.maximum);
        let mean = maximum * duration;
        if !(0.0..=700.0).contains(&mean) || self.rates.len() > 4 * mean.ceil() as usize + 64 {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        let previous = if self.rates.is_empty() { 1.0 } else { self.integrated_rate_product };
        let integrated = nonnegative_product_upper(rate, duration)?;
        let factor = (integrated / (self.rates.len() + 1) as f64).next_up();
        self.integrated_rate_product = nonnegative_product_upper(previous, factor)?;
        self.rates.push(rate);
        let order = self.rates.len() - 1;
        let rebuild = self.poisson.is_empty() || maximum > self.maximum;
        self.maximum = maximum;
        if order == 0 {
            return Ok(((-mean).exp(), -(-mean).exp_m1()));
        }
        if rebuild {
            self.poisson.clear();
            let mut weight = (-mean).exp();
            self.poisson.push(weight);
            for k in 1.. {
                weight *= mean / k as f64;
                self.poisson.push(weight);
                // Beyond twice the mean the remaining tail is <= this term.
                if k as f64 > 2.0 * mean && weight < f64::EPSILON.powi(2) {
                    break;
                }
            }
            self.tails.resize(self.poisson.len(), 0.0);
            let mut tail = 0.0;
            for (p, t) in self.poisson.iter().zip(&mut self.tails).rev() {
                *t = tail;
                tail += p;
            }
        }
        // Propagation supplies nondecreasing rates, so the first stage
        // still equals the maximum exactly when every stage used one rate.
        if self.rates.first() == Some(&self.maximum) {
            // At a constant rate, stage n is occupied exactly after n ticks.
            return Ok((
                self.poisson.get(order).copied().unwrap_or(0.0),
                self.tails.get(order).copied().unwrap_or(0.0),
            ));
        }
        if self.stage.is_empty() || rebuild {
            self.stage.clear();
            self.stage.resize(self.poisson.len(), 0.0);
            self.stage[0] = 1.0;
            let stay = 1.0 - self.rates[0] / self.maximum;
            for k in 1..self.stage.len() {
                self.stage[k] = self.stage[k - 1] * stay;
            }
            for pair in self.rates.windows(2) {
                qvi::check_decision_cancellation()?;
                Self::advance(&mut self.stage, pair[0] / self.maximum, pair[1] / self.maximum);
            }
        } else {
            let previous = self.rates[self.rates.len() - 2];
            Self::advance(&mut self.stage, previous / self.maximum, rate / self.maximum);
        }
        let mut endpoint = 0.0;
        let mut departed = 0.0;
        for ((stage, weight), tail) in self.stage.iter().zip(&self.poisson).zip(&self.tails) {
            endpoint += stage * weight;
            departed += stage * tail;
        }
        Ok((endpoint, departed * (rate / self.maximum)))
    }

    fn advance(stage: &mut [f64], previous_jump: f64, jump: f64) {
        let mut previous = std::mem::replace(&mut stage[0], 0.0);
        for k in 1..stage.len() {
            let mass = previous * previous_jump + stage[k - 1] * (1.0 - jump);
            previous = std::mem::replace(&mut stage[k], mass);
        }
    }
}
