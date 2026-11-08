//! Piecewise proportional hazards with exact, interval- and right-censoring.
//! A congestion state is shared by all deliveries/commands on a connection path.
use super::numeric::{Fit, FitOptions, Random, minimize};
use binance_protocol::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Clock {
    SendEffective,
    SendAck,
    MatchPrivate,
    MarketPublic,
    SocketQueue,
    DurableIntent,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hazard {
    /// Starts at zero. Last segment extends to infinity.
    pub knots: Vec<f64>,
    pub log_rates: Vec<f64>,
    pub coefficients: Vec<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Censor {
    Exact(f64),
    Interval { lower: f64, upper: f64 },
    Right(f64),
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sample {
    pub features: Vec<f64>,
    pub censor: Censor,
    /// Delayed-entry/left truncation: request was still unresolved at this age.
    pub entry: f64,
    pub weight: f64,
}
impl Hazard {
    pub fn validate(&self) -> Result<()> {
        if self.knots.is_empty()
            || self.knots[0] != 0.0
            || self.knots.len() != self.log_rates.len()
            || self.knots.iter().any(|x| !x.is_finite() || *x < 0.0)
            || self.knots.windows(2).any(|w| w[0] >= w[1])
            || self
                .log_rates
                .iter()
                .chain(&self.coefficients)
                .any(|x| !x.is_finite())
        {
            return Err("invalid piecewise hazard".into());
        }
        Ok(())
    }
    fn rates(&self, features: &[f64]) -> Result<Vec<f64>> {
        self.validate()?;
        if features.len() != self.coefficients.len() || features.iter().any(|x| !x.is_finite()) {
            return Err("latency condition schema".into());
        }
        let eta: f64 = self
            .coefficients
            .iter()
            .zip(features)
            .map(|(b, x)| b * x)
            .sum();
        let rates: Vec<f64> = self.log_rates.iter().map(|x| (x + eta).exp()).collect();
        if rates.iter().any(|r| !r.is_finite() || *r <= 0.0) {
            return Err("hazard overflow/underflow".into());
        }
        Ok(rates)
    }
    pub fn cumulative(&self, time: f64, features: &[f64]) -> Result<f64> {
        if !time.is_finite() || time < 0.0 {
            return Err("invalid latency duration".into());
        }
        let rates = self.rates(features)?;
        let mut total = 0.0;
        for (i, r) in rates.iter().enumerate() {
            super::compute::checkpoint()?;
            let end = self.knots.get(i + 1).copied().unwrap_or(time).min(time);
            if end > self.knots[i] {
                total += r * (end - self.knots[i]);
            }
            if end == time {
                break;
            }
        }
        if !total.is_finite() {
            return Err("cumulative hazard overflow".into());
        }
        Ok(total)
    }
    pub fn log_likelihood(&self, s: &Sample) -> Result<f64> {
        if !s.entry.is_finite() || s.entry < 0.0 || !s.weight.is_finite() || s.weight < 0.0 {
            return Err("invalid latency sample".into());
        }
        let entry = self.cumulative(s.entry, &s.features)?;
        let result = match s.censor {
            Censor::Exact(t) => {
                if t < s.entry {
                    return Err("event before left truncation".into());
                }
                let i = self.knots.partition_point(|x| *x <= t).saturating_sub(1);
                self.rates(&s.features)?[i].ln() - self.cumulative(t, &s.features)? + entry
            }
            Censor::Right(t) => {
                if t < s.entry {
                    return Err("censor before entry".into());
                }
                -self.cumulative(t, &s.features)? + entry
            }
            Censor::Interval { lower, upper } => {
                if lower < s.entry || upper <= lower {
                    return Err("invalid event interval".into());
                }
                let a = self.cumulative(lower, &s.features)?;
                let b = self.cumulative(upper, &s.features)?;
                -a + (-(-(b - a)).exp_m1()).ln() + entry
            }
        };
        if !result.is_finite() {
            return Err("zero/nonfinite latency likelihood".into());
        }
        Ok(result)
    }
    /// Conditional draw given survival to `age`; returns total age at delivery.
    pub fn sample(&self, age: f64, features: &[f64], rng: &mut Random) -> Result<f64> {
        self.quantile(age, rng.uniform(), features)
    }
    pub fn quantile(&self, age: f64, probability: f64, features: &[f64]) -> Result<f64> {
        if !probability.is_finite() || !(0.0..1.0).contains(&probability) {
            return Err("invalid latency quantile".into());
        }
        if !age.is_finite() || age < 0.0 {
            return Err("invalid unresolved request age".into());
        }
        let rates = self.rates(features)?;
        let mut exposure = -(-probability).ln_1p();
        for (i, r) in rates.iter().enumerate() {
            super::compute::checkpoint()?;
            let start = age.max(self.knots[i]);
            let end = self.knots.get(i + 1).copied().unwrap_or(f64::INFINITY);
            if end <= start {
                continue;
            }
            let available = r * (end - start);
            if exposure < available {
                let t = start + exposure / r;
                if !t.is_finite() {
                    return Err("latency sample overflow".into());
                }
                return Ok(t);
            }
            exposure -= available;
        }
        Err("improper latency tail".into())
    }
    pub fn fit(&self, samples: &[Sample], ridge: f64, options: &FitOptions) -> Result<(Self, Fit)> {
        self.validate()?;
        if samples.is_empty()
            || !ridge.is_finite()
            || ridge < 0.0
            || samples.iter().all(|s| s.weight == 0.0)
        {
            return Err("invalid hazard training set".into());
        }
        let start: Vec<f64> = self
            .log_rates
            .iter()
            .chain(&self.coefficients)
            .copied()
            .collect();
        let decode = |x: &[f64]| Self {
            knots: self.knots.clone(),
            log_rates: x[..self.knots.len()].to_vec(),
            coefficients: x[self.knots.len()..].to_vec(),
        };
        let fit = minimize(&start, options, |x| {
            let candidate = decode(x);
            let mut nll = 0.0;
            for s in samples {
                super::compute::checkpoint()?;
                nll -= s.weight * candidate.log_likelihood(s)?;
            }
            nll += ridge * candidate.coefficients.iter().map(|b| b * b).sum::<f64>();
            Ok(nll)
        })?;
        Ok((decode(&fit.parameters), fit))
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatencyModel {
    pub clocks: Vec<(Clock, Hazard)>,
}
impl LatencyModel {
    pub fn validate(&self) -> Result<()> {
        for clock in [
            Clock::SendEffective,
            Clock::SendAck,
            Clock::MatchPrivate,
            Clock::MarketPublic,
            Clock::SocketQueue,
            Clock::DurableIntent,
        ] {
            super::compute::checkpoint()?;
            if self.clocks.iter().filter(|(c, _)| *c == clock).count() != 1 {
                return Err("missing/duplicate latency clock".into());
            }
        }
        for (_, h) in &self.clocks {
            super::compute::checkpoint()?;
            h.validate()?;
        }
        Ok(())
    }
    pub fn get(&self, clock: Clock) -> Result<&Hazard> {
        self.clocks
            .iter()
            .find(|(c, _)| *c == clock)
            .map(|(_, h)| h)
            .ok_or("missing latency clock".into())
    }
}
