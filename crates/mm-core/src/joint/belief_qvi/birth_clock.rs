use super::{qvi, Result};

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
}

impl BirthClock {
    /// P(N(t)=n), P(N(t)>n) for stage n. Dividing the second by the
    /// stage rate gives its integrated occupation up to t.
    pub(super) fn weights(&mut self, rate: f64, duration: f64) -> Result<(f64, f64)> {
        qvi::check_decision_deadline()?;
        let mean = rate.max(self.maximum) * duration;
        if !(0.0..=700.0).contains(&mean) || self.rates.len() > 4 * mean.ceil() as usize + 64 {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        self.rates.push(rate);
        if rate > self.maximum {
            self.maximum = rate;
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
            self.stage.clear();
            self.stage.resize(self.poisson.len(), 0.0);
            self.stage[0] = 1.0;
            let stay = 1.0 - self.rates[0] / rate;
            for k in 1..self.stage.len() {
                self.stage[k] = self.stage[k - 1] * stay;
            }
            for pair in self.rates.windows(2) {
                Self::advance(&mut self.stage, pair[0] / rate, pair[1] / rate);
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
