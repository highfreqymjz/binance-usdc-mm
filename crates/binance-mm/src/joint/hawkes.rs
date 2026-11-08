use super::numeric::{Random, positive_mass, sigmoid, stability_certificate};
use binance_protocol::Result;
use serde::{Deserialize, Serialize};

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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Channel {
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
            if !c.cap.is_finite()
                || c.cap <= 0.0
                || !c.mark_scale.is_finite()
                || c.mark_scale <= 0.0
                || c.weights.len() != self.channels[0].weights.len()
                || c.weights.iter().any(|w| !w.is_finite())
            {
                return Err("invalid bounded queue-reactive baseline".into());
            }
            c.marks.validate()?;
        }
        for row in &self.excitation {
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
        if features.len() != self.channels[0].weights.len()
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
            for (j, v) in row.iter().enumerate() {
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
    pub fn validate(&self, p: &Parameters) -> Result<()> {
        if !self.time.is_finite()
            || self.h.len() != p.channels.len()
            || self.h.iter().any(|h| h.len() != p.beta.len()
                || h.iter().any(|v| !v.is_finite() || *v < 0.0))
        {
            return Err("invalid memory/time or kernel version".into());
        }
        Ok(())
    }
    pub fn empty(p: &Parameters, time: f64) -> Result<Self> {
        if !time.is_finite() {
            return Err("invalid memory origin".into());
        }
        Ok(Self {
            time,
            h: vec![vec![0.0; p.beta.len()]; p.channels.len()],
        })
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
            for (h, b) in row.iter_mut().zip(&p.beta) {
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
            for (j, a) in r.iter().enumerate() {
                for (k, v) in a.iter().enumerate() {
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
        self.validate(p)?;
        if !end.is_finite() || end < self.time {
            return Err("invalid exposure interval".into());
        }
        let dt = end - self.time;
        let mut v = p.baseline(features)?.iter().sum::<f64>() * dt;
        for row in &p.excitation {
            for (j, a) in row.iter().enumerate() {
                for (k, x) in a.iter().enumerate() {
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
    if p.channels.iter().any(|c| matches!(c.kind, EventKind::RemoveBid | EventKind::RemoveAsk)) {
        return Err("state-conditioned cancellation likelihood requires market paths".into());
    }
    let mut memory = Memory::empty(p, origin)?;
    let mut features = initial_features.to_vec();
    let mut nll = 0.0;
    for event in events {
        if event.time > end {
            return Err("training event after cutoff".into());
        }
        nll += memory.integrated_rate(p, &features, event.time)?;
        memory.advance(p, event.time)?;
        let rate = *memory
            .rates(p, &features)?
            .get(event.channel)
            .ok_or("unknown training channel")?;
        let lp = p.channels[event.channel].marks.log_probability(&event.mark);
        if rate <= 0.0 || !lp.is_finite() {
            return Err("unsupported event in likelihood".into());
        }
        nll -= rate.ln() + lp;
        memory.excite(p, event.channel, &event.mark)?;
        features = event.features_after.clone();
    }
    nll += memory.integrated_rate(p, &features, end)?;
    Ok(nll)
}
