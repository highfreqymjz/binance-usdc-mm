use super::{qvi, Result};
use crate::joint::numeric::nonnegative_product_upper;

/// Evaluate a local chain once. The consumer retains its own path labels and
/// projection error, while all consumers use the same occupation weights.
pub(super) fn propagate<S, Output>(
    mut state: S,
    mut rate: f64,
    duration: f64,
    tail_limit: f64,
    output: &mut Output,
    mut collect: impl FnMut(&mut Output, &S, f64, f64, bool, f64) -> Result<()>,
    mut advance: impl FnMut(&mut Output, S, f64, f64) -> Result<Option<(S, f64)>>,
) -> Result<()> {
    if !duration.is_finite() || duration < 0.0 {
        return Err("invalid birth clock duration".into());
    }
    if !tail_limit.is_finite() || tail_limit < 0.0 {
        return Err("invalid birth clock tail limit".into());
    }
    if duration == 0.0 {
        return collect(output, &state, 1.0, 0.0, true, 0.0);
    }
    if rate == 0.0 {
        return collect(output, &state, 1.0, 0.0, true, 0.0);
    }
    let mut clock = BirthClock::default();
    loop {
        let (endpoint, departed) = clock.weights(rate, duration)?;
        let departure_upper = clock.departure_upper();
        let stop = departure_upper <= tail_limit;
        qvi::profile::tally(qvi::profile::Stage::UniformTerm);
        let occupation = if clock.rates.len() == 1 && rate * duration == 0.0 {
            duration
        } else {
            departed / rate
        };
        collect(output, &state, endpoint, occupation, stop, departure_upper)?;
        if stop {
            return Ok(());
        }
        let Some((next, next_rate)) = advance(output, state, rate, departure_upper)? else {
            return Ok(());
        };
        state = next;
        rate = rate.max(next_rate);
    }
}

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
    adaptive: bool,
    integrated_rate_product: f64,
    duration: Option<f64>,
}

impl BirthClock {
    /// Upper bound on departure from the last evaluated stage. Integrating
    /// the first n+1 jump densities over their ordered times and bounding
    /// each survival factor by one gives h^(n+1) prod(rate_i)/(n+1)!.
    pub(super) fn departure_upper(&self) -> f64 {
        self.integrated_rate_product.min(1.0)
    }

    /// P(N(t)=n), P(N(t)>n) for stage n. Dividing the second by the
    /// stage rate gives its integrated occupation up to t.
    pub(super) fn weights(&mut self, rate: f64, duration: f64) -> Result<(f64, f64)> {
        qvi::check_decision_deadline()?;
        if !rate.is_finite() || rate <= 0.0 {
            return Err("invalid birth clock stage rate".into());
        }
        if !duration.is_finite() || duration < 0.0 {
            return Err("invalid birth clock duration".into());
        }
        if self.duration.is_some_and(|h| h != duration) {
            return Err("birth clock duration changed between stages".into());
        }
        self.duration = Some(duration);
        let maximum = rate.max(self.maximum);
        let mean = maximum * duration;
        if !(0.0..=700.0).contains(&mean) || self.rates.len() > 4 * mean.ceil() as usize + 64 {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        self.adaptive |= !self.rates.is_empty() && rate != self.maximum;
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
        if !self.adaptive {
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
                qvi::check_decision_deadline()?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn departure_encloses_tail_beyond_stored_poisson_terms() -> Result<()> {
        let mut clock = BirthClock::default();
        for _ in 0..40 {
            clock.weights(0.1, 1.0)?;
        }
        // The nominal Poisson series has already ended. The probability of
        // exactly forty ticks is still representable and strictly positive.
        let first_omitted = (1..=40).fold((-0.1_f64).exp(), |p, k| p * 0.1 / f64::from(k));
        assert!(clock.departure_upper() >= first_omitted && first_omitted > 0.0);
        assert!(clock.departure_upper() < 1e-83);
        assert!(clock.weights(0.1, 2.0).is_err());
        Ok(())
    }

    #[test]
    fn stage_and_occupation_match_two_exponential_clocks() -> Result<()> {
        for (a, b) in [(2.0_f64, 7.0_f64), (7.0, 2.0), (4.0, 4.0)] {
            for h in [0.000_001, 0.25, 2.0] {
                let mut clock = BirthClock::default();
                let (p0, left0) = clock.weights(a, h)?;
                let (p1, left1) = clock.weights(b, h)?;
                let first = -(-a * h).exp_m1();
                let stage_one = if a == b {
                    a * h * (-a * h).exp()
                } else {
                    a / (b - a) * (-a * h).exp() * -(-(b - a) * h).exp_m1()
                };
                assert!((p0 - (-a * h).exp()).abs() < 1e-14);
                assert!((left0 - first).abs() < 1e-14);
                assert!((p1 - stage_one).abs() < 1e-14);
                assert!((left1 / b - (first - stage_one) / b).abs() < 1e-14);
            }
        }
        Ok(())
    }
}
