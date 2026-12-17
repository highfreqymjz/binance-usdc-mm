//! Public paired forecasts. No private order state or quote selection here.
use super::model::Model;
use crate::{
    Result,
    joint::{hawkes::Parameters, response::PriceResponse},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

pub(crate) const CLOCKS: [u64; 7] = [
    10_000_000,
    50_000_000,
    100_000_000,
    250_000_000,
    500_000_000,
    1_000_000_000,
    5_000_000_000,
];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Block {
    n: u64,
    mean: f64,
    m2: f64,
    waiting: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Paired(Vec<Block>);
impl Paired {
    fn push(&mut self, mut x: f64) {
        for i in 0..u64::BITS as usize {
            if self.0.len() == i {
                self.0.push(Block::default())
            }
            let b = &mut self.0[i];
            b.n = b.n.saturating_add(1);
            let d = x - b.mean;
            b.mean += d / b.n as f64;
            b.m2 += d * (x - b.mean);
            if let Some(prev) = b.waiting.take() {
                x = (prev + x) * 0.5;
            } else {
                b.waiting = Some(x);
                break;
            }
        }
    }
    fn interval(&self) -> Option<[f64; 2]> {
        // Non-overlapping blocks of about sqrt(n) observations. Approximate
        // normal interval for the paired loss difference, not a trade gate.
        let n = self.0.first()?.n;
        let b = self.0.get((n.ilog2() / 2) as usize)?;
        if b.n < 2 {
            return None;
        }
        let half = 1.959963984540054 * (b.m2.max(0.) / (b.n as f64 * (b.n - 1) as f64)).sqrt();
        Some([b.mean - half, b.mean + half])
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Metrics {
    pub windows: u64,
    pub interrupted: u64,
    pub mid_mse: f64,
    pub raw_mse: f64,
    pub frozen_mse: f64,
    pub fair_mse: Option<f64>,
    pub fair_skill: Option<f64>,
    pub raw_skill: Option<f64>,
    pub adaptive_raw_skill: Option<f64>,
    pub bias_ticks: Option<f64>,
    pub alpha: Option<f64>,
    pub beta: Option<f64>,
    pub count_actual_minus_forecast: [f64; 2],
    pub count_mse: [f64; 2],
    pub variance_mse: f64,
    pub frozen_variance_mse: f64,
    pub fair_gain_ticks2_ci95: Option<[f64; 2]>,
    pub adaptation_gain_ticks2_ci95: Option<[f64; 2]>,
    pub last_origin_ns: u64,
    pub last_model_epoch: u64,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Series {
    m: Metrics,
    x: f64,
    y: f64,
    xx: f64,
    xy: f64,
    fair: Paired,
    adapt: Paired,
    open: Option<Window>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Window {
    start: u64,
    end: u64,
    epoch: u64,
    mid: f64,
    last: f64,
    until: u64,
    counts: [u64; 2],
    raw: f64,
    price: Option<f64>,
    frozen: f64,
    expected: [f64; 2],
    qv: f64,
    reference_qv: f64,
}
impl Series {
    fn advance(&mut self, now: u64, mid: f64, until: u64, counts: [u64; 2]) {
        let Some(mut o) = self.open.take() else { return };
        if o.until <= now.min(o.end) || now < o.start {
            self.m.interrupted = self.m.interrupted.saturating_add(1);
            return;
        }
        if now <= o.end {
            o.last = mid;
            o.until = until;
        }
        if now < o.end {
            self.open = Some(o);
            return;
        }
        let y = o.last - o.mid;
        let m = &mut self.m;
        m.windows = m.windows.saturating_add(1);
        m.last_origin_ns = o.start;
        m.last_model_epoch = o.epoch;
        let n = m.windows as f64;
        let update = |mean: &mut f64, v: f64| *mean += (v - *mean) / n;
        // Fixed-clock comparisons have no calibrated forecast. They must
        // never report an uncalibrated raw forecast as Fair Value.
        if let Some(price)=o.price {
            let x=price-o.mid;
            let dx=x-self.x;
            update(&mut self.x,x);
            update(&mut self.y,y);
            self.xx+=dx*(x-self.x);
            self.xy+=dx*(y-self.y);
            if self.xx>0. {
                let b=self.xy/self.xx;
                m.beta=Some(b);
                m.alpha=Some(self.y-b*self.x);
            }
            let loss=(x-y).powi(2);
            update(m.bias_ticks.get_or_insert(0.),x-y);
            update(m.fair_mse.get_or_insert(0.),loss);
            self.fair.push(y*y-loss);
            m.fair_gain_ticks2_ci95=self.fair.interval();
        }
        let raw = (o.raw - o.last).powi(2);
        let frozen = (o.frozen - o.last).powi(2);
        update(&mut m.mid_mse, y * y);
        update(&mut m.raw_mse, raw);
        update(&mut m.frozen_mse, frozen);
        update(&mut m.variance_mse, (o.qv - y * y).powi(2));
        update(&mut m.frozen_variance_mse, (o.reference_qv - y * y).powi(2));
        for j in 0..2 {
            let error = counts[j].saturating_sub(o.counts[j]) as f64 - o.expected[j];
            update(&mut m.count_actual_minus_forecast[j], error);
            update(&mut m.count_mse[j], error * error);
        }
        let skill = |a: f64, b: f64| (b > 0.).then(|| 1. - a / b);
        m.fair_skill = m.fair_mse.and_then(|loss|skill(loss, m.mid_mse));
        m.raw_skill = skill(m.raw_mse, m.mid_mse);
        m.adaptive_raw_skill = skill(m.raw_mse, m.frozen_mse);
        self.adapt.push(frozen - raw);
        m.adaptation_gain_ticks2_ci95 = self.adapt.interval();
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Reference {
    epoch: u64,
    law: Parameters,
    response: Arc<PriceResponse>,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Evaluation {
    reference: Option<Arc<Reference>>,
    clocks: BTreeMap<u64, Series>,
    production: BTreeMap<u64, BTreeMap<u64, Series>>,
    counts: [u64; 2],
    previous: [u64; 2],
    last_ns: Option<u64>,
    failure: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub reference_epoch: Option<u64>,
    pub fixed_ns: BTreeMap<u64, Metrics>,
    pub production_by_lag_and_horizon_ns: BTreeMap<u64, BTreeMap<u64, Metrics>>,
    pub unavailable: Option<String>,
}
impl Evaluation {
    pub(crate) fn report(&self) -> Report {
        let map = |b: &BTreeMap<u64, Series>| b.iter().map(|(&k, v)| (k, v.m.clone())).collect();
        Report {
            reference_epoch: self.reference.as_ref().map(|r| r.epoch),
            fixed_ns: map(&self.clocks),
            production_by_lag_and_horizon_ns: self.production.iter().map(|(&lag, b)| (lag, map(b))).collect(),
            unavailable: self.failure.clone(),
        }
    }
    pub(crate) fn trade(&mut self, side: i8) {
        let i = usize::from(side > 0);
        self.counts[i] = self.counts[i].saturating_add(1);
    }
    pub(crate) fn interrupt(&mut self) {
        for s in self
            .clocks
            .values_mut()
            .chain(self.production.values_mut().flat_map(|b| b.values_mut()))
        {
            if s.open.take().is_some() {
                s.m.interrupted = s.m.interrupted.saturating_add(1);
            }
        }
        self.last_ns = None;
    }
    pub(crate) fn observe(
        &mut self,
        model: &Model,
        epoch: u64,
        now: u64,
        mid: f64,
        until: u64,
        production: Option<(u64, u64, f64)>,
        inputs: impl FnOnce() -> Result<(Vec<Vec<f64>>, Vec<f64>)>,
    ) {
        // A later event cannot supply an earlier deadline's count.
        if self.last_ns.is_some_and(|t| t > now) {
            self.interrupt();
        }
        for s in self
            .clocks
            .values_mut()
            .chain(self.production.values_mut().flat_map(|b| b.values_mut()))
        {
            let counts = if s.open.as_ref().is_some_and(|o| now > o.end) {
                self.previous
            } else {
                self.counts
            };
            s.advance(now, mid, until, counts);
        }
        self.previous = self.counts;
        self.last_ns = Some(now);
        let p = &model.market.parameters;
        let Ok(r) = &model.public_response else {
            self.failure = model.public_response.as_ref().err().cloned();
            return;
        };
        if !p.joint_support() || model.market.qualification.is_none() || model.market.adaptive_updates == 0 {
            return;
        }
        let due = |t: u64| {
            t as f64 * 1e-9 <= r.maximum_seconds && self.clocks.get(&t).is_none_or(|s| s.open.is_none())
        };
        let mut tasks = Vec::new();
        for t in CLOCKS {
            if due(t) {
                tasks.push((t, None))
            }
        }
        if let Some((lag, t, price)) = production {
            tasks.push((t, Some((lag, price))))
        }
        if tasks.is_empty() {
            return;
        }
        let first = self.reference.is_none();
        let reference = self.reference.get_or_insert_with(|| {
            Arc::new(Reference {
                epoch,
                law: p.clone(),
                response: r.clone(),
            })
        });
        let run = || -> Result<()> {
            let (memory, z) = inputs()?;
            let live = p.baseline(&z)?;
            let old = reference.law.baseline(&z)?;
            let op = r.operator(p)?;
            let fixed = reference.response.operator(&reference.law)?;
            let d = r.conditioned(&z)?;
            let frozen = reference.response.conditioned(&z)?;
            op.numerical_check(&memory, &live, &d)?;
            fixed.numerical_check(&memory, &old, &frozen)?;
            for (t, price) in tasks {
                if t as f64 * 1e-9 > reference.response.maximum_seconds {
                    continue;
                }
                let Some(end) = now.checked_add(t) else { continue };
                let (current, delta, qv) = op.forecast_moments(&memory, &live, t, &d)?;
                let (_, reference_delta, reference_qv) = fixed.forecast_moments(&memory, &old, t, &frozen)?;
                let raw = mid + delta;
                let shadow = mid + reference_delta;
                if ![raw, shadow, qv, reference_qv].iter().all(|v| v.is_finite()) {
                    return Err("invalid forecast moments".into());
                }
                let series = if let Some((lag, _)) = price {
                    self.production.entry(lag).or_default()
                } else {
                    &mut self.clocks
                };
                let s = series.entry(t).or_default();
                if s.open.is_none() {
                    s.open = Some(Window {
                        start: now,
                        end,
                        epoch,
                        mid,
                        last: mid,
                        until,
                        counts: self.counts,
                        raw,
                        price: price.map(|(_, p)| p),
                        frozen: shadow,
                        expected: [current[1], current[0]],
                        qv,
                        reference_qv,
                    });
                }
            }
            Ok(())
        };
        self.failure = run().err();
        if first && self.failure.is_some() {
            self.reference = None;
        }
    }
}
