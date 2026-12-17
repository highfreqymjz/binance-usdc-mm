//! Predictable log likelihood differences. Shared packet-size and unordered
//! mark factorials cancel. QR and Poisson retain the adaptive quantity law.
use super::{
    hawkes::{Mark, Memory, Parameters, packet::DirectionScore},
    online::OnlineStats,
};
use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Comparison {
    live_rates: Vec<f64>,
    rates: [Vec<f64>; 3],
    gains: [f64; 3],
    labels: Vec<Vec<(i64, u64)>>,
    directions: Vec<DirectionScore>,
    size: u64,
    pub failure: Option<String>,
}

impl Default for Comparison {
    fn default() -> Self {
        Self {
            live_rates: vec![],
            rates: Default::default(),
            gains: [0.; 3],
            labels: vec![],
            directions: vec![],
            size: 0,
            failure: None,
        }
    }
}
impl Comparison {
    pub fn per_event(&self, stats: &OnlineStats) -> Option<[f64; 3]> {
        let n = stats.channels.iter().map(|c| c.events as f64).sum::<f64>();
        if n == 0. || self.failure.is_some() || stats.unsupported_events != 0 || stats.exposure_seconds <= 0.
        {
            return None;
        }
        Some(self.gains.map(|x| x / n))
    }
    pub fn observe(
        &mut self,
        stats: &OnlineStats,
        live: &Parameters,
        seed: &Parameters,
        time: f64,
        events: &[(usize, i64)],
    ) {
        if self.failure.is_none()
            && let Err(e) = self.advance(stats, live, seed, time, events)
        {
            self.failure = Some(e);
        }
    }
    fn advance(
        &mut self,
        stats: &OnlineStats,
        live: &Parameters,
        seed: &Parameters,
        time: f64,
        events: &[(usize, i64)],
    ) -> Result<()> {
        let Some(memory) = stats.memory.as_ref() else {
            return Ok(());
        };
        if time < memory.time || (time == memory.time && stats.at_initial_boundary) {
            return Ok(());
        }
        if time > memory.time {
            if live.beta != seed.beta
                || live.channels.len() != seed.channels.len()
                || live
                    .channels
                    .iter()
                    .zip(&seed.channels)
                    .any(|(a, b)| a.kind != b.kind || a.mark_scale != b.mark_scale)
            {
                return Err("frozen memory basis changed".into());
            }
            let dt = time - memory.time;
            let qr = live.baseline(&stats.features)?;
            let integrate = |p: &Parameters, mut mu: Vec<f64>| -> Result<(Vec<f64>, f64)> {
                let mut h = memory.clone();
                let mut integral = mu.clone();
                h.compensate_and_advance(p, time, &mut integral)?;
                mu = Memory::excited_rates(p, &h.h, mu)?;
                Ok((mu, integral.iter().sum()))
            };
            let (adaptive, area) = integrate(live, qr.clone())?;
            let (frozen, seed_area) = integrate(seed, seed.baseline(&stats.features)?)?;
            // Fix the constant-rate reference once at the first predictable
            // state, including stationary offspring, with no future data.
            if self.rates[0].is_empty() {
                let h = seed.stationary_mean_memory(&stats.features)?;
                self.rates[0] = Memory::excited_rates(seed, &h, seed.baseline(&stats.features)?)?;
            }
            self.rates[1] = qr;
            self.rates[2] = frozen;
            for j in 0..3 {
                let other = if j == 2 {
                    seed_area
                } else {
                    dt * self.rates[j].iter().sum::<f64>()
                };
                self.gains[j] += other - area;
            }
            self.directions = vec![
                DirectionScore::new(live),
                DirectionScore::new(live),
                DirectionScore::new(live),
                DirectionScore::new(seed),
            ];
            self.labels = vec![Vec::new(); adaptive.len()];
            self.size = 0;
            self.live_rates = adaptive;
        }
        for &(side, lots) in events {
            self.size += 1;
            let mut scores = [0.; 4];
            for (i, rates) in std::iter::once(&self.live_rates)
                .chain(self.rates.iter())
                .enumerate()
            {
                let rate = *rates.get(side).ok_or("comparison channel missing")?;
                let mut value = rate.ln();
                if self.size > 1 {
                    let total = rates.iter().sum::<f64>();
                    let d = &mut self.directions[i];
                    let old = d.log;
                    d.extend(self.size, side, &self.labels, rates, total)?;
                    value += d.log - old - total.ln();
                }
                scores[i] = value;
            }
            let mark = Mark {
                quantity: lots,
                offset: 0,
            };
            for j in 0..3 {
                self.gains[j] += scores[0] - scores[j + 1];
            }
            self.gains[2] += live.channels[side].marks.log_category_probability(&mark)
                - seed.channels[side].marks.log_category_probability(&mark);
            if self.labels[side].is_empty() {
                self.labels[side].push((lots, 1));
            }
        }
        if self.gains.iter().any(|v| !v.is_finite()) {
            return Err("unsupported likelihood reference".into());
        }
        Ok(())
    }
}
