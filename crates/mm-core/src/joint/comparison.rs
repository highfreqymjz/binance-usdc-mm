//! Predictable log likelihood differences. Shared packet-size and unordered
//! mark factorials cancel. Both sides use the full joint Hawkes law.
use super::{
    hawkes::{Mark, Memory, Parameters, packet::DirectionScore},
    online::OnlineStats,
};
use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Comparison {
    live_rates: Vec<f64>,
    frozen_rates: Vec<f64>,
    gain: f64,
    labels: Vec<Vec<(i64, u64)>>,
    directions: Vec<DirectionScore>,
    size: u64,
    pub failure: Option<String>,
}

impl Default for Comparison {
    fn default() -> Self {
        Self {
            live_rates: vec![],
            frozen_rates: Vec::new(),
            gain: 0.,
            labels: vec![],
            directions: vec![],
            size: 0,
            failure: None,
        }
    }
}
impl Comparison {
    pub fn per_event(&self, stats: &OnlineStats) -> Option<f64> {
        let n = stats.channels.iter().map(|c| c.events as f64).sum::<f64>();
        if n == 0.
            || self.failure.is_some()
            || stats.unsupported_events != 0
            || stats.exposure_seconds <= 0.
        {
            return None;
        }
        Some(self.gain / n)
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
            let integrate = |p: &Parameters, mut mu: Vec<f64>| -> Result<(Vec<f64>, f64)> {
                let mut h = memory.clone();
                let mut integral = mu.clone();
                h.compensate_and_advance(p, time, &mut integral)?;
                mu = Memory::excited_rates(p, &h.h, mu)?;
                Ok((mu, integral.iter().sum()))
            };
            let (adaptive, area) = integrate(live, live.baseline(&stats.features)?)?;
            let (frozen, seed_area) = integrate(seed, seed.baseline(&stats.features)?)?;
            self.frozen_rates = frozen;
            self.gain += seed_area - area;
            self.directions = vec![DirectionScore::new(live), DirectionScore::new(seed)];
            self.labels = vec![Vec::new(); adaptive.len()];
            self.size = 0;
            self.live_rates = adaptive;
        }
        for &(side, lots) in events {
            self.size += 1;
            let mut scores = [0.; 2];
            for (i, rates) in [&self.live_rates, &self.frozen_rates]
                .into_iter()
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
            self.gain += scores[0] - scores[1];
            self.gain += live.channels[side].marks.log_category_probability(&mark)
                - seed.channels[side].marks.log_category_probability(&mark);
            if self.labels[side].is_empty() {
                self.labels[side].push((lots, 1));
            }
        }
        if !self.gain.is_finite() {
            return Err("unsupported likelihood reference".into());
        }
        Ok(())
    }
}
