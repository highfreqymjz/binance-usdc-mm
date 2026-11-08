use super::numeric::{Random, positive_mass, sigmoid, stability_certificate};
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Mark {
    pub quantity: i64,
    /// Tick offset from the best quote of the affected side; signed for adds.
    pub offset: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkBin {
    pub lower: i64,
    pub upper: i64,
    pub offset: i64,
    pub probability: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkLaw {
    pub bins: Vec<MarkBin>,
    /// An unbounded geometric tail, not a maximum observed quantity cutoff.
    pub tail_start: i64,
    pub tail_probability: f64,
    pub tail_success: f64,
    pub tail_offset: i64,
}
impl MarkLaw {
    pub fn validate(&self) -> Result<()> {
        let mut mass = vec![self.tail_probability];
        if self.tail_start <= 0
            || !self.tail_success.is_finite()
            || self.tail_success <= 0.0
            || self.tail_success >= 1.0
        {
            return Err("invalid unbounded mark tail".into());
        }
        for (i, b) in self.bins.iter().enumerate() {
            super::compute::checkpoint()?;
            if b.lower <= 0
                || b.upper < b.lower
                || b.upper >= self.tail_start
                || self.bins[..i]
                    .iter()
                    .any(|a| a.offset == b.offset && a.lower <= b.upper && b.lower <= a.upper)
            {
                return Err("overlapping/invalid mark bins".into());
            }
            mass.push(b.probability);
        }
        if (positive_mass(&mass)? - 1.0).abs() > 1e-10 {
            return Err("mark law is not normalized".into());
        }
        Ok(())
    }
    pub fn log_probability(&self, mark: &Mark) -> f64 {
        if mark.quantity >= self.tail_start && mark.offset == self.tail_offset {
            return self.tail_probability.ln()
                + self.tail_success.ln()
                + (mark.quantity - self.tail_start) as f64 * (-self.tail_success).ln_1p();
        }
        self.bins
            .iter()
            .find(|b| {
                b.offset == mark.offset && b.lower <= mark.quantity && mark.quantity <= b.upper
            })
            .map_or(f64::NEG_INFINITY, |b| {
                b.probability.ln() - ((b.upper - b.lower + 1) as f64).ln()
            })
    }
    /// Finite physical support, conditional on the current removable quantities.
    /// The geometric tail is integrated analytically, not clipped at a sample cap.
    pub fn bounded_mass(&self, bounds: &BTreeMap<i64, i64>) -> Result<f64> {
        self.validate()?;
        if bounds.values().any(|n| *n < 0) {
            return Err("negative mark support".into());
        }
        let mut mass = 0.0;
        for b in &self.bins {
            super::compute::checkpoint()?;
            let hi = b.upper.min(bounds.get(&b.offset).copied().unwrap_or(0));
            if hi >= b.lower {
                mass += b.probability * (hi - b.lower + 1) as f64 / (b.upper - b.lower + 1) as f64;
            }
        }
        let max = bounds.get(&self.tail_offset).copied().unwrap_or(0);
        if max >= self.tail_start {
            let count = max - self.tail_start + 1;
            mass +=
                self.tail_probability * (-(count as f64 * (-self.tail_success).ln_1p()).exp_m1());
        }
        Ok(mass)
    }
    pub fn bounded_log_probability(&self, mark: &Mark, bounds: &BTreeMap<i64, i64>) -> Result<f64> {
        let mass = self.bounded_mass(bounds)?;
        if mass == 0.0
            || mark.quantity <= 0
            || mark.quantity > bounds.get(&mark.offset).copied().unwrap_or(0)
        {
            return Ok(f64::NEG_INFINITY);
        }
        Ok(self.log_probability(mark) - mass.ln())
    }
    pub fn sample_bounded(&self, bounds: &BTreeMap<i64, i64>, rng: &mut Random) -> Result<Mark> {
        self.bounded_mass(bounds)?;
        let mut weights = Vec::with_capacity(self.bins.len() + 1);
        for b in &self.bins {
            super::compute::checkpoint()?;
            let hi = b.upper.min(bounds.get(&b.offset).copied().unwrap_or(0));
            weights.push(if hi >= b.lower {
                b.probability * (hi - b.lower + 1) as f64 / (b.upper - b.lower + 1) as f64
            } else {
                0.0
            });
        }
        let max = bounds.get(&self.tail_offset).copied().unwrap_or(0);
        let cdf = if max >= self.tail_start {
            -((max - self.tail_start + 1) as f64 * (-self.tail_success).ln_1p()).exp_m1()
        } else {
            0.0
        };
        weights.push(self.tail_probability * cdf);
        let i = rng.categorical(&weights)?;
        if i < self.bins.len() {
            let b = &self.bins[i];
            let hi = b.upper.min(bounds[&b.offset]);
            let q = b.lower + (rng.uniform() * (hi - b.lower + 1) as f64).floor() as i64;
            if q > hi {
                return Err("bounded uniform mark rounding exceeded support".into());
            }
            Ok(Mark {
                quantity: q,
                offset: b.offset,
            })
        } else {
            let n = (-rng.uniform() * cdf).ln_1p() / (-self.tail_success).ln_1p();
            if !n.is_finite() || n >= i64::MAX as f64 {
                return Err("bounded tail overflow".into());
            }
            let q = self
                .tail_start
                .checked_add(n.floor() as i64)
                .ok_or("bounded tail overflow")?;
            if q > max {
                return Err("bounded geometric mark rounding exceeded support".into());
            }
            Ok(Mark {
                quantity: q,
                offset: self.tail_offset,
            })
        }
    }
    pub fn sample(&self, rng: &mut Random) -> Result<Mark> {
        let mut weights: Vec<f64> = self.bins.iter().map(|b| b.probability).collect();
        weights.push(self.tail_probability);
        let i = rng.categorical(&weights)?;
        if i == self.bins.len() {
            let n = (rng.uniform().ln() / (-self.tail_success).ln_1p()).floor();
            if !n.is_finite() || n >= i64::MAX as f64 {
                return Err("mark tail quantity overflow".into());
            }
            Ok(Mark {
                quantity: self
                    .tail_start
                    .checked_add(n as i64)
                    .ok_or("mark overflow")?,
                offset: self.tail_offset,
            })
        } else {
            let b = &self.bins[i];
            Ok(Mark {
                quantity: b.lower + (rng.uniform() * (b.upper - b.lower + 1) as f64).floor() as i64,
                offset: b.offset,
            })
        }
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum EventKind {
    ConsumeBid,
    ConsumeAsk,
    AddBid,
    AddAsk,
    RemoveBid,
    RemoveAsk,
    ReferenceUp,
    ReferenceDown,
    MarkUp,
    MarkDown,
}
pub fn unit_price_step() -> f64 {
    1.0
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Channel {
    /// Numerical price grid for exogenous reference/mark innovations; quantity
    /// marks on trade/add/cancel channels remain integer lots.
    #[serde(default = "unit_price_step")]
    pub price_step: f64,
    pub kind: EventKind,
    pub cap: f64,
    pub weights: Vec<f64>,
    pub mark_scale: f64,
    pub marks: MarkLaw,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Parameters {
    pub beta: Vec<f64>,
    pub excitation: Vec<Vec<Vec<f64>>>,
    pub channels: Vec<Channel>,
}
impl Parameters {
    pub fn validate(&self, margin: f64, iterations: usize) -> Result<()> {
        let n = self.channels.len();
        if n == 0
            || self.beta.is_empty()
            || self.beta.iter().any(|b| !b.is_finite() || *b <= 0.0)
            || self.excitation.len() != n
            || self.channels[0].weights.is_empty()
        {
            return Err("invalid Hawkes dimensions".into());
        }
        for c in &self.channels {
            super::compute::checkpoint()?;
            if !c.price_step.is_finite()
                || c.price_step <= 0.0
                || !c.cap.is_finite()
                || c.cap <= 0.0
                || !c.mark_scale.is_finite()
                || c.mark_scale <= 0.0
                || c.weights.len() != self.channels[0].weights.len()
                || c.weights.iter().any(|w| !w.is_finite())
            {
                return Err("invalid bounded queue-reactive baseline".into());
            }
            if !matches!(
                c.kind,
                EventKind::ReferenceUp
                    | EventKind::ReferenceDown
                    | EventKind::MarkUp
                    | EventKind::MarkDown
            ) && c.price_step != 1.0
            {
                return Err("quantity channels require unit price-step metadata".into());
            }
            c.marks.validate()?;
        }
        for row in &self.excitation {
            super::compute::checkpoint()?;
            if row.len() != n
                || row.iter().any(|a| {
                    a.len() != self.beta.len() || a.iter().any(|v| !v.is_finite() || *v < 0.0)
                })
            {
                return Err("invalid excitation tensor".into());
            }
        }
        stability_certificate(&self.integrated(), margin, iterations)?;
        Ok(())
    }
    pub fn integrated(&self) -> Vec<Vec<f64>> {
        self.excitation
            .iter()
            .map(|r| r.iter().map(|a| a.iter().sum()).collect())
            .collect()
    }
    pub fn baseline(&self, features: &[f64]) -> Result<Vec<f64>> {
        if features.len()
            != self
                .channels
                .first()
                .ok_or("empty baseline model")?
                .weights
                .len()
            || features.iter().any(|v| !v.is_finite())
        {
            return Err("feature schema mismatch".into());
        }
        self.channels
            .iter()
            .map(|c| {
                let x: f64 = c.weights.iter().zip(features).map(|(w, x)| w * x).sum();
                if !x.is_finite() {
                    return Err("baseline linear predictor overflow".into());
                }
                Ok(c.cap * sigmoid(x))
            })
            .collect()
    }
}
/// Certificate for every permitted switch, using one elementwise dominating B.
pub fn validate_ensemble(models: &[Parameters], margin: f64, iterations: usize) -> Result<f64> {
    let first = models.first().ok_or("empty parameter ensemble")?;
    let n = first.channels.len();
    let mut dominating = vec![vec![0.0_f64; n]; n];
    for m in models {
        super::compute::checkpoint()?;
        m.validate(margin, iterations)?;
        if m.channels.len() != n
            || m.channels
                .iter()
                .zip(&first.channels)
                .any(|(a, b)| a.kind != b.kind || a.weights.len() != b.weights.len())
        {
            return Err("incompatible hidden-state channels".into());
        }
        for (i, row) in m.integrated().iter().enumerate() {
            super::compute::checkpoint()?;
            for (j, v) in row.iter().enumerate() {
                super::compute::checkpoint()?;
                dominating[i][j] = dominating[i][j].max(*v);
            }
        }
    }
    Ok(stability_certificate(&dominating, margin, iterations)?.0)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Memory {
    pub time: f64,
    pub h: Vec<Vec<f64>>,
}
impl Memory {
    pub fn empty(p: &Parameters, time: f64) -> Result<Self> {
        if !time.is_finite() {
            return Err("invalid memory origin".into());
        }
        Ok(Self {
            time,
            h: vec![vec![0.0; p.beta.len()]; p.channels.len()],
        })
    }
    pub fn validate(&self, p: &Parameters) -> Result<()> {
        if !self.time.is_finite()
            || self.h.len() != p.channels.len()
            || p.excitation.len() != p.channels.len()
            || self
                .h
                .iter()
                .any(|r| r.len() != p.beta.len() || r.iter().any(|v| !v.is_finite() || *v < 0.0))
            || p.excitation
                .iter()
                .any(|r| r.len() != p.channels.len() || r.iter().any(|ks| ks.len() != p.beta.len()))
        {
            return Err("memory dimensions, values or kernel version invalid".into());
        }
        Ok(())
    }
    pub fn advance(&mut self, p: &Parameters, time: f64) -> Result<()> {
        if !time.is_finite()
            || time < self.time
            || self.h.len() != p.channels.len()
            || self
                .h
                .iter()
                .any(|h| h.len() != p.beta.len() || h.iter().any(|v| !v.is_finite() || *v < 0.0))
        {
            return Err("invalid memory/time or kernel version".into());
        }
        for row in &mut self.h {
            super::compute::checkpoint()?;
            for (h, b) in row.iter_mut().zip(&p.beta) {
                super::compute::checkpoint()?;
                *h *= (-b * (time - self.time)).exp();
            }
        }
        self.time = time;
        Ok(())
    }
    pub fn rates(&self, p: &Parameters, features: &[f64]) -> Result<Vec<f64>> {
        self.validate(p)?;
        let mut out = p.baseline(features)?;
        for (e, r) in p.excitation.iter().enumerate() {
            super::compute::checkpoint()?;
            for (j, a) in r.iter().enumerate() {
                super::compute::checkpoint()?;
                for (k, v) in a.iter().enumerate() {
                    super::compute::checkpoint()?;
                    out[e] += v * self.h[j][k];
                }
            }
        }
        if out.iter().any(|v| !v.is_finite() || *v < 0.0) {
            return Err("intensity overflow".into());
        }
        Ok(out)
    }
    pub fn integrated_rate(&self, p: &Parameters, features: &[f64], end: f64) -> Result<f64> {
        self.integrated_rate_enabled(p, features, end, &vec![true; p.channels.len()])
    }
    pub fn integrated_rate_enabled(
        &self,
        p: &Parameters,
        features: &[f64],
        end: f64,
        enabled: &[bool],
    ) -> Result<f64> {
        self.validate(p)?;
        if !end.is_finite() || end < self.time || enabled.len() != p.channels.len() {
            return Err("invalid exposure interval".into());
        }
        let dt = end - self.time;
        let mut v = p
            .baseline(features)?
            .iter()
            .zip(enabled)
            .filter(|(_, on)| **on)
            .map(|(v, _)| *v)
            .sum::<f64>()
            * dt;
        for (row, on) in p.excitation.iter().zip(enabled) {
            super::compute::checkpoint()?;
            if !on {
                continue;
            }
            for (j, a) in row.iter().enumerate() {
                super::compute::checkpoint()?;
                for (k, x) in a.iter().enumerate() {
                    super::compute::checkpoint()?;
                    v += x * self.h[j][k] * (-(-p.beta[k] * dt).exp_m1()) / p.beta[k];
                }
            }
        }
        if !v.is_finite() {
            return Err("integrated intensity overflow".into());
        }
        Ok(v)
    }
    pub fn excite(&mut self, p: &Parameters, event: usize, mark: &Mark) -> Result<()> {
        self.validate(p)?;
        let c = p.channels.get(event).ok_or("unknown event channel")?;
        if mark.quantity <= 0 {
            return Err("invalid event mark".into());
        }
        let g = mark.quantity as f64 / (mark.quantity as f64 + c.mark_scale);
        for (h, b) in self.h[event].iter_mut().zip(&p.beta) {
            super::compute::checkpoint()?;
            *h += b * g;
            if !h.is_finite() {
                return Err("memory overflow".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExactEvent {
    pub time: f64,
    pub channel: usize,
    pub mark: Mark,
    pub features_after: Vec<f64>,
    #[serde(default)]
    pub mark_context_after: Option<MarkContext>,
}
/// Only for actually observed latent events or data-augmentation paths. Public
/// aggTrade/depth rows must instead go through the marginal observation bridge.
pub fn exact_nll(
    p: &Parameters,
    initial_features: &[f64],
    origin: f64,
    end: f64,
    events: &[ExactEvent],
) -> Result<f64> {
    exact_nll_with_context(p, initial_features, origin, end, events, None)
}

/// Initial support covers the no-event exposure; each event supplies the next
/// interval support. Missing cancellation context is an error, not an approximation.
pub fn exact_nll_with_context(
    p: &Parameters,
    initial_features: &[f64],
    origin: f64,
    end: f64,
    events: &[ExactEvent],
    initial_context: Option<&MarkContext>,
) -> Result<f64> {
    p.validate(0.0, 10000)?;
    let mut context = initial_context.cloned().unwrap_or_else(|| MarkContext {
        bounds: vec![None; p.channels.len()],
        allowed_offsets: vec![],
    });
    let mut memory = Memory::empty(p, origin)?;
    let mut features = initial_features.to_vec();
    let mut nll = 0.0;
    for event in events {
        super::compute::checkpoint()?;
        if event.time > end {
            return Err("training event after cutoff".into());
        }
        let enabled = context.enabled(p)?;
        nll += memory.integrated_rate_enabled(p, &features, event.time, &enabled)?;
        memory.advance(p, event.time)?;
        let rate = *memory
            .rates(p, &features)?
            .get(event.channel)
            .ok_or("unknown training channel")?;
        let lp = context.log_probability(p, event.channel, &event.mark)?;
        if rate <= 0.0 || !lp.is_finite() {
            return Err("unsupported event in likelihood".into());
        }
        nll -= rate.ln() + lp;
        memory.excite(p, event.channel, &event.mark)?;
        features = event.features_after.clone();
        context = event
            .mark_context_after
            .clone()
            .unwrap_or_else(|| MarkContext {
                bounds: vec![None; p.channels.len()],
                allowed_offsets: vec![],
            });
    }
    nll += memory.integrated_rate_enabled(p, &features, end, &context.enabled(p)?)?;
    Ok(nll)
}

/// Per-channel support is the physical external quantity by signed tick offset.
/// None denotes the original unbounded law and is forbidden for cancellation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkContext {
    pub bounds: Vec<Option<BTreeMap<i64, i64>>>,
    #[serde(default)]
    pub allowed_offsets: Vec<Option<BTreeSet<i64>>>,
}
impl MarkContext {
    fn offset_law(&self, p: &Parameters, i: usize) -> Result<MarkLaw> {
        let c = p.channels.get(i).ok_or("unknown mark channel")?;
        let mut law = c.marks.clone();
        if let Some(Some(allowed)) = self.allowed_offsets.get(i) {
            for bin in &mut law.bins {
                if !allowed.contains(&bin.offset) {
                    bin.probability = 0.0;
                }
            }
            if !allowed.contains(&law.tail_offset) {
                law.tail_probability = 0.0;
            }
            let mass = law.bins.iter().map(|b| b.probability).sum::<f64>() + law.tail_probability;
            if mass > 0.0 {
                for bin in &mut law.bins {
                    bin.probability /= mass;
                }
                law.tail_probability /= mass;
            }
        }
        Ok(law)
    }
    fn mass(&self, p: &Parameters, i: usize) -> Result<f64> {
        let c = &p.channels[i];
        let bounded = matches!(
            c.kind,
            EventKind::RemoveBid
                | EventKind::RemoveAsk
                | EventKind::ReferenceDown
                | EventKind::MarkDown
        );
        let passive = matches!(c.kind, EventKind::AddBid | EventKind::AddAsk);
        let offsets = self.allowed_offsets.get(i).and_then(Option::as_ref);
        if bounded && self.bounds[i].is_none() {
            return Err("bounded physical event requires mark context".into());
        }
        if !bounded && self.bounds[i].is_some() {
            return Err("unexpected quantity bound for event channel".into());
        }
        if offsets.is_some() && !passive {
            return Err("unexpected offset filter for event channel".into());
        }
        if passive
            && offsets.is_none()
            && c.marks
                .bins
                .iter()
                .map(|b| b.offset)
                .chain([c.marks.tail_offset])
                .any(|o| o != 0)
        {
            return Err("passive offset support requires geometry context".into());
        }
        if let Some(bound) = &self.bounds[i] {
            c.marks.bounded_mass(bound)
        } else if let Some(allowed) = offsets {
            Ok(c.marks
                .bins
                .iter()
                .filter(|b| allowed.contains(&b.offset))
                .map(|b| b.probability)
                .sum::<f64>()
                + if allowed.contains(&c.marks.tail_offset) {
                    c.marks.tail_probability
                } else {
                    0.0
                })
        } else {
            Ok(1.0)
        }
    }
    pub fn enabled(&self, p: &Parameters) -> Result<Vec<bool>> {
        if self.bounds.len() != p.channels.len()
            || (!self.allowed_offsets.is_empty() && self.allowed_offsets.len() != p.channels.len())
        {
            return Err("mark context dimensions".into());
        }
        (0..p.channels.len())
            .map(|i| Ok(self.mass(p, i)? > 0.0))
            .collect()
    }
    pub fn log_probability(&self, p: &Parameters, channel: usize, mark: &Mark) -> Result<f64> {
        self.enabled(p)?;
        let mass = self.mass(p, channel)?;
        if mass == 0.0 {
            return Ok(f64::NEG_INFINITY);
        }
        if let Some(bound) = &self.bounds[channel] {
            p.channels[channel]
                .marks
                .bounded_log_probability(mark, bound)
        } else {
            if self
                .allowed_offsets
                .get(channel)
                .and_then(Option::as_ref)
                .is_some_and(|s| !s.contains(&mark.offset))
            {
                return Ok(f64::NEG_INFINITY);
            }
            Ok(p.channels[channel].marks.log_probability(mark) - mass.ln())
        }
    }
    pub fn sample(&self, p: &Parameters, channel: usize, rng: &mut Random) -> Result<Mark> {
        self.enabled(p)?;
        if self.mass(p, channel)? == 0.0 {
            return Err("empty physical mark support".into());
        }
        if let Some(bound) = &self.bounds[channel] {
            p.channels[channel].marks.sample_bounded(bound, rng)
        } else {
            self.offset_law(p, channel)?.sample(rng)
        }
    }
}
