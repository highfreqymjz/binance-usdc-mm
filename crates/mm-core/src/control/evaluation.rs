//! Public paired forecasts. No private order state or quote selection here.
use super::model::Model;
use crate::{
    Result,
    joint::{hawkes::Parameters, response::PriceResponse},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Metrics {
    pub windows: u64,
    pub interrupted: u64,
    pub mid_mse: f64,
    pub raw_mse: f64,
    pub frozen_windows: u64,
    pub paired_raw_mse: Option<f64>,
    pub frozen_mse: Option<f64>,
    pub fair_mse: Option<f64>,
    pub fair_skill: Option<f64>,
    pub raw_skill: Option<f64>,
    pub adaptive_raw_skill: Option<f64>,
    /// Mean realized change minus the prediction, as in calibration.
    pub bias_ticks: Option<f64>,
    pub count_actual_minus_forecast: [f64; 2],
    pub count_mse: [f64; 2],
    pub variance_mse: f64,
    pub frozen_variance_mse: Option<f64>,
    pub last_origin_ns: u64,
    pub last_model_epoch: u64,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Series {
    m: Metrics,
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
    predicted_change: f64,
    frozen: Option<(f64, f64)>,
    expected: [f64; 2],
    qv: f64,
}
impl Series {
    fn advance(&mut self, now: u64, mid: f64, until: u64, counts: [u64; 2]) {
        let Some(mut o) = self.open.take() else {
            return;
        };
        // A fresh endpoint observed no later than the deadline replaces
        // the previous quote. A later observation can never backfill it.
        if now < o.start
            || (now <= o.end && o.until < now)
            || (now > o.end && o.until <= o.end)
            || (now == o.end && until <= o.end)
        {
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
        {
            let x = o.predicted_change;
            let loss = (x - y).powi(2);
            update(m.bias_ticks.get_or_insert(0.), y - x);
            update(m.fair_mse.get_or_insert(0.), loss);
        }
        let raw = (o.raw - y).powi(2);
        update(&mut m.mid_mse, y * y);
        update(&mut m.raw_mse, raw);
        if let Some((delta, qv)) = o.frozen {
            m.frozen_windows = m.frozen_windows.saturating_add(1);
            let paired = m.frozen_windows as f64;
            let score = |slot: &mut Option<f64>, loss: f64| {
                let mean = slot.get_or_insert(0.);
                *mean += (loss - *mean) / paired;
            };
            score(&mut m.paired_raw_mse, raw);
            score(&mut m.frozen_mse, (delta - y).powi(2));
            score(&mut m.frozen_variance_mse, (qv - y * y).powi(2));
        }
        update(&mut m.variance_mse, (o.qv - y * y).powi(2));
        for j in 0..2 {
            let error = counts[j].saturating_sub(o.counts[j]) as f64 - o.expected[j];
            update(&mut m.count_actual_minus_forecast[j], error);
            update(&mut m.count_mse[j], error * error);
        }
        let skill = |a: f64, b: f64| (b > 0.).then(|| 1. - a / b);
        m.fair_skill = m.fair_mse.and_then(|loss| skill(loss, m.mid_mse));
        m.raw_skill = skill(m.raw_mse, m.mid_mse);
        m.adaptive_raw_skill = m
            .paired_raw_mse
            .zip(m.frozen_mse)
            .and_then(|(a, b)| skill(a, b));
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
    selected: Series,
    production: BTreeMap<u64, BTreeMap<u64, Series>>,
    counts: [u64; 2],
    previous: [u64; 2],
    last_ns: Option<u64>,
    failure: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub reference_epoch: Option<u64>,
    pub selected: Metrics,
    pub production_by_lag_and_horizon_ns: BTreeMap<u64, BTreeMap<u64, Metrics>>,
    pub unavailable: Option<String>,
}
/// This cut only. Production groups by side, raw moments retain channel order.
pub(crate) struct LiveForecast {
    pub horizon: u64,
    pub change: f64,
    pub moments: ([f64; 2], f64, f64),
}

impl Evaluation {
    pub(crate) fn report(&self) -> Report {
        let map = |b: &BTreeMap<u64, Series>| b.iter().map(|(&k, v)| (k, v.m.clone())).collect();
        Report {
            reference_epoch: self.reference.as_ref().map(|r| r.epoch),
            selected: self.selected.m.clone(),
            production_by_lag_and_horizon_ns: self
                .production
                .iter()
                .map(|(&lag, b)| (lag, map(b)))
                .collect(),
            unavailable: self.failure.clone(),
        }
    }
    pub(crate) fn trade(&mut self, side: i8) {
        let i = usize::from(side > 0);
        self.counts[i] = self.counts[i].saturating_add(1);
    }
    pub(crate) fn interrupt(&mut self) {
        for s in std::iter::once(&mut self.selected)
            .chain(self.production.values_mut().flat_map(|b| b.values_mut()))
        {
            if s.open.take().is_some() {
                s.m.interrupted = s.m.interrupted.saturating_add(1);
            }
        }
        self.last_ns = None;
    }
    pub(crate) fn advance_labels(&mut self, now: u64, mid: f64, until: u64) {
        // A later event cannot supply an earlier deadline's count.
        if self.last_ns.is_some_and(|t| t > now) {
            self.interrupt();
        }
        for s in std::iter::once(&mut self.selected)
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
    }
    pub(crate) fn retain_horizons(&mut self, active: &[u64]) {
        self.production.retain(|_, rows| {
            rows.retain(|h, series| series.open.is_some() || active.binary_search(h).is_ok());
            !rows.is_empty()
        });
    }

    pub(crate) fn observe<'a>(
        &mut self,
        model: &Model,
        epoch: u64,
        now: u64,
        mid: f64,
        until: u64,
        production: Option<LiveForecast>,
        inputs: impl FnOnce() -> Result<(&'a [Vec<f64>], &'a [f64])>,
    ) {
        self.advance_labels(now, mid, until);
        let p = &model.market.parameters;
        let Ok(r) = &model.public_response else {
            self.failure = model.public_response.as_ref().err().cloned();
            return;
        };
        if !p.joint_support()
            || model.market.qualification.is_none()
            || model.market.adaptive_updates == 0
        {
            return;
        }
        let Some(LiveForecast { horizon: t, change, moments: (current, delta, qv) }) = production else { return };
        let lag = 0;
        let Some(end) = now.checked_add(t) else { return };
        let first = self.reference.is_none();
        let reference = self.reference.get_or_insert_with(|| {
            Arc::new(Reference {
                epoch,
                law: p.clone(),
                response: r.clone(),
            })
        });
        let run = || -> Result<()> {
            if !delta.is_finite() || !qv.is_finite() || !change.is_finite() {
                return Err("invalid forecast moments".into());
            }
            let mut issue = None;
            let shadow = if t as f64 * 1e-9 > reference.response.maximum_seconds {
                None
            } else if epoch == reference.epoch {
                // The reference is this exact installed law. Calibration
                // already evaluated these raw moments on this memory cut.
                Some(((mid + delta) - mid, qv))
            } else {
                let frozen = (|| -> Result<_> {
                    let (memory, z) = inputs()?;
                    let old = reference.law.baseline(z)?;
                    let fixed = reference.response.operator(&reference.law)?;
                    let marks = reference.response.conditioned(z)?;
                    fixed.numerical_check(memory, &old, &marks)?;
                    fixed.forecast_moments(memory, &old, t, &marks)
                })();
                match frozen {
                    Ok((_, x, v)) if x.is_finite() && v.is_finite() => Some(((mid + x) - mid, v)),
                    Ok(_) => { issue = Some("invalid frozen forecast".into()); None }
                    Err(error) => { issue = Some(error); None }
                }
            };
            let window = Window {
                start: now, end, epoch, mid, last: mid, until, counts: self.counts,
                raw: (mid + delta) - mid, predicted_change: change, frozen: shadow,
                expected: [current[1], current[0]], qv,
            };
            // One non-overlapping stream across horizon switches, distinct
            // from the per-horizon selection statistics.
            self.selected.open.get_or_insert_with(|| window.clone());
            self.production.entry(lag).or_default().entry(t).or_default().open.get_or_insert(window);
            issue.map_or(Ok(()), Err)
        };
        self.failure = run().err();
        if first && self.failure.is_some() && self.production.is_empty() {
            self.reference = None;
        }
    }
}
