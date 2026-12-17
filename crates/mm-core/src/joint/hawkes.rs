pub mod batch;
pub mod packet;
use super::numeric::{StabilityWorkspace, nonnegative_add_upper, nonnegative_product_upper, positive_mass_of, sigmoid_pair};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// For d=a+s >= 16 use Euler-Maclaurin on [a,a+n), averaged
// over n integer quantities. Through B12 the next digamma
// remainder is <= 1/(12*d^14). Compute the integral as a/d +
// (s/d)*(1-log1p(x)/x) so very large scales do not erase g.
fn bin_strength(first: i64, count: i64, s: f64) -> f64 {
    let mut head = 0.;
    let mut used = 0;
    while used < count && (count <= 16 || (first + used) as f64 + s < 16.) {
        let q = (first + used) as f64;
        head += q / (q + s);
        used += 1;
    }
    if used == count {
        return head / count as f64;
    }
    let a = (first + used) as f64;
    let n = (count - used) as f64;
    let d = a + s;
    let x = n / d;
    let log = x.ln_1p();
    let integral = if x <= 0.5 {
        // Alternating series, 53 powers suffice at x <= 1/2.
        let mut sum = 0.;
        for i in (1..=f64::MANTISSA_DIGITS).rev() {
            sum = x * (1. / f64::from(i + 1) - sum);
        }
        sum
    } else {
        1. - log / x
    };
    let mut correction = -0.5 / (d + n);
    let inv = 1. / d;
    let mut power = inv;
    for (k, c) in [
        1. / 12.,
        -1. / 120.,
        1. / 252.,
        -1. / 240.,
        1. / 132.,
        -691. / 32760.,
    ]
    .into_iter()
    .enumerate()
    {
        correction += c * power * (-2. * (k + 1) as f64 * log).exp_m1() / n;
        power *= inv * inv;
    }
    let average = a / d + (s / d) * (integral + correction);
    (head + n * average) / count as f64
}
#[test]
fn uniform_excitation_is_stable_on_wide_bins() {
    for n in [1, 16, 17, 18, 100, 100_001] {
        for a in [1, 16, 1000, 1_000_000_000] {
            for scale in [0.25, 16., 1e6, 1e20, 1e200] {
                let mut expected = 0.;
                let mut carry = 0.;
                for i in 0..n {
                    let q = (a + i) as f64;
                    let value = q / (q + scale) - carry;
                    let next = expected + value;
                    carry = (next - expected) - value;
                    expected = next;
                }
                let ratio = bin_strength(a, n, scale) * n as f64 / expected;
                assert!((ratio - 1.).abs() < 4e-15, "{a} {n} {scale} {ratio}");
            }
        }
    }
}
// With Q = a + N, P(N=n) = p(1-p)^n, put d = a+s and y=d*t.
// Integrate E[Q exp(-(Q+s)t)] over t >= 0 by the geometric generating
// function. The integrand apart from exp(-y) is positive and decreasing.
// Consequently the relative remainder past L is <= exp(-L). The first
// pole is at d*log(1-p) <= -d*p. Double panels from min(1,d*p) to keep
// it at least a panel width away. No work proportional to E[N].
fn tail_strength(a: f64, s: f64, p: f64) -> f64 {
    let d = a + s;
    let r = 1.0 - p;
    // When geometric weights decay by at least a factor two
    // per step, sum directly. Bound the remaining strength by
    // min(1, E[Q | N>=n] / d) times the surviving probability.
    if r <= 0.5 {
        let mut sum = 0.;
        let mut carry = 0.;
        let mut survival = 1.;
        for n in 0..=f64::MAX_EXP {
            let q = a + f64::from(n);
            let term = survival * p * (q / (q + s)) - carry;
            let next = sum + term;
            carry = (next - sum) - term;
            sum = next;
            survival *= r;
            if survival * ((q + 1. + r / p) / d).min(1.) <= f64::EPSILON * sum {
                return sum;
            }
        }
        return sum;
    }
    // If p*d is subnormal, E[s/(Q+s)] <= p*d*(-ln p)/(1-p)
    // from Q >= 1+N, smaller than half an ulp at one.
    if d * p < f64::MIN_POSITIVE {
        return 1.;
    }
    // Positive nodes and weights of the symmetric 16-point Gauss rule.
    const RULE: [(f64, f64); 8] = [
        (0.09501250983763744, 0.1894506104550685),
        (0.2816035507792589, 0.1826034150449236),
        (0.4580167776572274, 0.16915651939500254),
        (0.6178762444026438, 0.14959598881657673),
        (0.755404408355003, 0.12462897125553387),
        (0.8656312023878318, 0.09515851168249279),
        (0.9445750230732326, 0.06225352393864789),
        (0.9894009349916499, 0.027152459411754095),
    ];
    let limit = -(f64::EPSILON / 4.).ln();
    let mut left = 0.;
    let mut right = (d * p).min(1.);
    let mut sum = 0.;
    let mut carry = 0.;
    while left < limit {
        let half = (right - left) * 0.5;
        let mid = left + half;
        for (node, w) in RULE {
            for y in [mid - half * node, mid + half * node] {
                let t = -y / d;
                let den = p - r * t.exp_m1();
                let value = w
                    * (-y).exp()
                    * (p / den)
                    * (half * (a / d) + (half / den) * (r * t.exp() / d));
                let corrected = value - carry;
                let next = sum + corrected;
                carry = (next - sum) - corrected;
                sum = next;
            }
        }
        left = right;
        right = (2. * right).min(limit);
    }
    sum
}
#[cfg(test)]
mod strength_checks {
    use super::tail_strength;
    #[test]
    fn geometric_tail_matches_direct_moments_and_extreme_scales() {
        for a in [1., 7., 10_000.] {
            for s in [0.25, 1., 25., 1e8, 1e20] {
                for p in [0.001, 0.01, 0.1, 0.5, 0.95, 0.99999] {
                    let mut expected = 0.;
                    let mut weight = p;
                    let mut comp = 0.;
                    for i in 0..50_000 {
                        let q = a + i as f64;
                        let add = weight * (q / (q + s)) - comp;
                        let next = expected + add;
                        comp = (next - expected) - add;
                        expected = next;
                        weight *= 1. - p;
                        if weight == 0. {
                            break;
                        }
                    }
                    let actual = tail_strength(a, s, p);
                    assert!(
                        (actual / expected - 1.).abs() < 2e-13,
                        "a={a} s={s} p={p} estimate={actual} reference={expected}"
                    );
                }
            }
        }
        for p in [1e-25, 1e-120, 1e-290, 1e-308] {
            let value = tail_strength(1., 1. / p, p);
            // Exponential limit, 1-e E1(1).
            assert!((value - 0.4036526376768059).abs() < 3e-14, "{p} {value}");
        }
        assert!((tail_strength(1., 1., 1e-30) - 1.).abs() < 2e-15);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Mark {
    pub quantity: i64,
    /// Tick offset from the best quote of the affected side; signed for adds.
    pub offset: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MarkBin {
    pub lower: i64,
    pub upper: i64,
    pub offset: i64,
    pub probability: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MarkLaw {
    pub bins: Vec<MarkBin>,
    /// Geometric tail, a point mass when all observed sizes equal one.
    pub tail_start: i64,
    pub tail_probability: f64,
    pub tail_success: f64,
    pub tail_offset: i64,
    /// The effective events the law rests on: the categories' counts sum
    /// to it (each category's probability times it is its count), and the
    /// tail successes use the same empirical, time-discounted evidence.
    pub fit_events: f64,
    pub fit_tail_events: f64,
}
impl MarkLaw {
    /// Compare the declared mark categories independently of fitted probabilities.
    pub fn same_support(&self, other: &Self) -> bool {
        self.tail_start == other.tail_start
            && (self.tail_success==1.)==(other.tail_success==1.)
            && self.tail_offset == other.tail_offset
            && self.bins.len() == other.bins.len()
            && self.bins.iter().zip(&other.bins).all(|(a, b)| {
                (a.lower, a.upper, a.offset) == (b.lower, b.upper, b.offset)
            })
    }
    pub fn validate(&self) -> Result<()> {
        if self.tail_start <= 0
            || !(self.fit_events.is_finite() && self.fit_events > 0.0)
            || !(self.fit_tail_events.is_finite() && self.fit_tail_events > 0.0)
            || !self.tail_success.is_finite()
            || self.tail_success <= 0.0
            || self.tail_success > 1.0
        {
            return Err("invalid unbounded mark tail".into());
        }
        for (i, b) in self.bins.iter().enumerate() {
            if b.lower <= 0
                || b.upper < b.lower
                || b.upper >= self.tail_start
                || (i > 0 && (self.bins[i - 1].offset, self.bins[i - 1].upper) >= (b.offset, b.lower))
            {
                return Err("overlapping/invalid mark bins".into());
            }
        }
        let mass = std::iter::once(self.tail_probability).chain(self.bins.iter().map(|b| b.probability));
        if (positive_mass_of(mass)? - 1.0).abs() > 1e-10 {
            return Err("mark law is not normalized".into());
        }
        Ok(())
    }
    /// Validated finite bins are ordered by offset, then quantity.
    pub fn bin_index(&self, offset: i64, quantity: i64) -> Option<usize> {
        let i = self.bins.partition_point(|b| (b.offset, b.upper) < (offset, quantity));
        self.bins.get(i).filter(|b| b.offset == offset && b.lower <= quantity).map(|_| i)
    }

    pub fn log_probability(&self, mark: &Mark) -> f64 {
        if mark.quantity >= self.tail_start && mark.offset == self.tail_offset {
            if self.tail_success==1. {
                return if mark.quantity==self.tail_start {self.tail_probability.ln()}else{f64::NEG_INFINITY};
            }
            return self.tail_probability.ln()
                + self.tail_success.ln()
                + (mark.quantity - self.tail_start) as f64 * (-self.tail_success).ln_1p();
        }
        self.bin_index(mark.offset, mark.quantity).map(|i| &self.bins[i])
            .map_or(f64::NEG_INFINITY, |b| {
                b.probability.ln() - ((b.upper - b.lower + 1) as f64).ln()
            })
    }
    /// P(offset, lower <= Q <= upper) for a validated physical mark law. None is
    /// an open-ended upper limit. Integrate each component before summing: the
    /// difference of two rounded tail CDFs can erase a positive sweep row.
    pub fn quantity_interval_mass(
        &self,
        offset: i64,
        lower: i64,
        upper: Option<i64>,
    ) -> Result<f64> {
        let mut mass = 0.0;
        self.visit_finite_quantities(offset, lower, upper, |_, _, part| {
            mass += part;
            Ok(())
        })?;
        if let Some((_, part)) = self.geometric_quantity_mass(offset, lower, upper) {
            if part == 0.0 {
                return Err("positive geometric mark mass underflows".into());
            }
            mass += part;
        }
        if !mass.is_finite() {
            return Err("nonfinite physical mark interval mass".into());
        }
        Ok(mass)
    }
    fn visit_finite_quantities(
        &self,
        offset: i64,
        lower: i64,
        upper: Option<i64>,
        mut visit: impl FnMut(i64, i64, f64) -> Result<()>,
    ) -> Result<()> {
        if lower < 1 || upper.is_some_and(|hi| hi < lower) {
            return Err("invalid physical quantity interval".into());
        }
        for bin in self.bins.iter().filter(|bin| bin.offset == offset && bin.probability > 0.0) {
            let lo = lower.max(bin.lower);
            let hi = upper.map_or(bin.upper, |hi| bin.upper.min(hi));
            if hi >= lo {
                let part = bin.probability
                    * ((hi - lo + 1) as f64 / (bin.upper - bin.lower + 1) as f64);
                if part == 0.0 {
                    return Err("positive finite mark mass underflows".into());
                }
                visit(lo, hi, part)?;
            }
        }
        Ok(())
    }

    fn geometric_quantity_mass(
        &self,
        offset: i64,
        lower: i64,
        upper: Option<i64>,
    ) -> Option<(i64, f64)> {
        let lo = lower.max(self.tail_start);
        if self.tail_offset == offset
            && (self.tail_success<1. || lo==self.tail_start)
            && self.tail_probability > 0.0
            && upper.is_none_or(|hi| lo <= hi)
        {
            return Some((lo, self.tail_probability * self.geometric_weight(self.tail_start, lo, upper)));
        }
        None
    }

    /// P(lo <= Q <= hi | Q >= origin) inside the geometric component.
    /// Cancel the common survival analytically, before either absolute
    /// probability is rounded. A zero for a nonempty interval means the
    /// caller must keep a coarser partition, never delete the interval.
    fn geometric_weight(&self, origin: i64, lo: i64, hi: Option<i64>) -> f64 {
        if self.tail_success==1. {return if lo==origin {1.}else{0.}}
        let log_survival = (-self.tail_success).ln_1p();
        let survival = ((lo - origin) as f64 * log_survival).exp();
        let fraction = hi.map_or(1.0, |end| {
            -((end - lo + 1) as f64 * log_survival).exp_m1()
        });
        survival * fraction
    }


    /// First moment in lots under the validated mark law. Each finite
    /// interval is uniform. The geometric tail counts failures before success.
    pub fn mean_lots(&self) -> Result<f64> {
        let finite: f64 = self.bins.iter().map(|bin|
            bin.probability * (bin.lower as f64 + bin.upper as f64) * 0.5
        ).sum();
        let tail = if self.tail_probability > 0. {
            self.tail_probability * (self.tail_start as f64 + (1. - self.tail_success) / self.tail_success)
        } else { 0. };
        let mean = finite + tail;
        if mean.is_finite() && mean > 0. { Ok(mean) } else { Err("invalid mark mean in lots".into()) }
    }

    /// E[g(Q)] for g(q) = q/(q + s) (`Channel::excitation_strength`) under
    /// this law, every offset together (g reads the quantity only). A bin
    /// is uniform over its quantities. Integrate long geometric tails
    /// using their generating function instead of walking every lot.
    // Category mass and geometric tail uncertainty conditional on the fitted scale.
    pub(super) fn strength_risk(&self,s:f64)->Result<(f64,f64)> {
        let mean=self.mean_strength(s)?;
        let eps=f64::EPSILON.cbrt();
        let slope=(self.mean_strength(s*eps.exp())?-self.mean_strength(s*(-eps).exp())?)/(2.*eps);
        let mut dispersion=self.bins.iter().filter(|b|b.probability>0.).map(|b|
            b.probability*(bin_strength(b.lower,b.upper-b.lower+1,s)-mean).powi(2)).sum::<f64>();
        let mut tail=0.;
        if self.tail_probability>0. {
            let p=self.tail_success;
            let f=|q|tail_strength(self.tail_start as f64,s,q);
            dispersion+=self.tail_probability*(f(p)-mean).powi(2);
            if p<1. {
                let lo=p*(1.-eps);
                let hi=(p*(1.+eps)).min(1.);
                let derivative=(f(hi)-f(lo))/(hi-lo);
                tail=(self.tail_probability*derivative).powi(2)*p*(1.-p)/(self.fit_tail_events/p);
            }
        }
        Ok((dispersion/self.fit_events+tail,slope))
    }

    pub fn mean_strength(&self, scale: f64) -> Result<f64> {
        self.validate()?;
        if !(scale.is_finite() && scale > 0.0) {
            return Err("invalid excitation scale".into());
        }
        let mut mean = 0.0;
        for bin in self.bins.iter().filter(|bin| bin.probability > 0.0) {
            let count = bin.upper - bin.lower + 1;
            mean += bin.probability * bin_strength(bin.lower, count, scale);
        }
        if self.tail_probability > 0.0 {
            mean += self.tail_probability * tail_strength(self.tail_start as f64, scale, self.tail_success);
        }
        if !(mean.is_finite() && (0.0..=1.0 + 1e-12).contains(&mean)) {
            return Err("mean excitation strength is not a probability-weighted strength".into());
        }
        Ok(mean.min(1.0))
    }

    /// Finite physical support, conditional on the current removable quantities.
    /// The geometric tail is integrated analytically, not clipped at a sample cap.
    pub fn bounded_mass(&self, bounds: &BTreeMap<i64, i64>) -> Result<f64> {
        self.validate()?;
        if bounds.values().any(|n| *n < 0) {
            return Err("negative mark support".into());
        }
        bounds
            .iter()
            .filter(|(_, hi)| **hi > 0)
            .try_fold(0.0, |mass, (&offset, &hi)| {
                Ok(mass + self.quantity_interval_mass(offset, 1, Some(hi))?)
            })
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum EventKind {
    ConsumeBid,
    ConsumeAsk,
    TradeAt { bid: bool, ticks: u64 },
    NetDepth { bid: bool, ticks: u64, increase: bool },
    AddBid,
    AddAsk,
    RemoveBid,
    RemoveAsk,
    ReferenceUp,
    ReferenceDown,
    MarkUp,
    MarkDown,
}
impl EventKind {
    pub fn trade(bid: bool, ticks: u64) -> Self {
        match (bid, ticks) {
            (true, 0) => Self::ConsumeBid,
            (false, 0) => Self::ConsumeAsk,
            _ => Self::TradeAt { bid, ticks },
        }
    }

    /// Price marks are attributed to the two aggressor directions.
    /// Indices here are the canonical buy, sell order of the public basis.
    pub fn trade_direction(self) -> Option<usize> {
        match self {
            Self::ConsumeAsk => Some(0),
            Self::ConsumeBid => Some(1),
            Self::TradeAt { bid, .. } => Some(usize::from(bid)),
            _ => None,
        }
    }

    /// Compact response index in the same order as the trade rows of the ladder.
    pub fn impact_index(self) -> Option<usize> {
        let side = self.trade_direction()?;
        let ticks = match self { Self::TradeAt { ticks, .. } => usize::try_from(ticks).ok()?, _ => 0 };
        ticks.checked_mul(2)?.checked_add(side)
    }

    pub fn ladder(last_tick: usize) -> impl Iterator<Item = Self> {
        (0..=last_tick as u64).flat_map(|ticks| [
            Self::trade(false, ticks), Self::trade(true, ticks),
            Self::NetDepth { bid: false, ticks, increase: true },
            Self::NetDepth { bid: false, ticks, increase: false },
            Self::NetDepth { bid: true, ticks, increase: true },
            Self::NetDepth { bid: true, ticks, increase: false },
        ])
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Channel {
    pub kind: EventKind,
    pub cap: f64,
    pub weights: Vec<f64>,
    pub mark_scale: f64,
    pub marks: MarkLaw,
}
impl Channel {
    pub(super) fn baseline(&self, features: &[f64]) -> Result<f64> {
        Ok(self.cap * self.baseline_fractions(features)?.0)
    }

    pub(super) fn baseline_fractions(&self, features: &[f64]) -> Result<(f64, f64)> {
        let predictor: f64 = self.weights.iter().zip(features).map(|(w, x)| w * x).sum();
        if !predictor.is_finite() {
            return Err("baseline linear predictor overflow".into());
        }
        Ok(sigmoid_pair(predictor))
    }

    pub fn excitation_strength(&self, lots: i64) -> Result<f64> {
        if lots < 1 || !self.mark_scale.is_finite() || self.mark_scale <= 0.0 {
            return Err("invalid excitation quantity or scale".into());
        }
        let q = lots as f64;
        let value = q / (q + self.mark_scale);
        if !value.is_finite() || value <= 0.0 {
            return Err("invalid excitation strength".into());
        }
        Ok(value)
    }


}


/// Unit convention (normalised kernel, final design §5.1):
///   phi_ejk(t) = A_ejk * beta_k * g * exp(-beta_k t),
///   h_jk(t+dt) = exp(-beta_k dt) h_jk(t) + beta_k * g(mark),
/// so mu and h are in 1/s, A and g = q/(q + mark_scale) are dimensionless,
/// beta is in 1/s, and the integrated kernel (branching matrix) is
///   `B_ej = E[K] sum_k A_ejk * E[g_j]`,
/// independent of beta. `validate` bounds the baseline over its full feature
/// domain by each channel's cap and certifies a subcritical E[K] sum_k A_ejk, an
/// upper bound of B because 0 <= g < 1. With finite initial memory these
/// provide a dominating non-explosive Hawkes process; they do not bound
/// instantaneous intensity on every path or prove coupled-book stationarity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Parameters {
    /// Covered book changes per second and time-weighted baseline rates.
    pub book_exposure_seconds: f64,
    pub book_refresh_hz: f64,
    pub mean_baseline: Vec<f64>,
    /// (K, number of nonempty covered packets), strictly increasing K.
    /// One exogenous multiplicity draw per arrival, followed by K exchangeable
    /// marked labels drawn from the common pre-jump intensities.
    pub packet_sizes: Vec<(u64, u64)>,
    pub shared_direction: f64,
    pub beta: Vec<f64>,
    pub excitation: Vec<Vec<Vec<f64>>>,
    pub channels: Vec<Channel>,
}
impl Parameters {
    /// A quiet level contributes its compensator. Directional trade evidence
    /// is required across the observed ladder. Pricing checks impact per row.
    pub fn scored_trade_directions(&self,events:impl ExactSizeIterator<Item=u64>)->bool{
        if events.len()!=self.channels.len(){return false}
        let mut seen=[false;2];
        for (c,n) in self.channels.iter().zip(events){
            if n>0 && let Some(side)=c.kind.trade_direction(){seen[side]=true;}
        }
        seen==[true,true]
    }

    pub fn joint_support(&self) -> bool {
        let n = self.channels.len();
        n >= 6 && n.is_multiple_of(6)
            && self.channels.iter().map(|c| c.kind).eq(EventKind::ladder(n / 6 - 1))
            && self.beta.len() >= 2 && self.beta.windows(2).all(|w| w[0] < w[1])
    }

    /// Every source must reach every target, possibly through other levels.
    /// Sparse fitted edges are allowed. A disconnected trade-only block is not.
    pub fn connected_ladder(&self) -> bool {
        let n = self.channels.len();
        if !self.joint_support() || self.excitation.len() != n
            || self.excitation.iter().any(|row| row.len() != n) {
            return false;
        }
        [false, true].into_iter().all(|reverse| {
            let mut reached = vec![false; n];
            reached[0] = true;
            let mut pending = vec![0];
            while let Some(i) = pending.pop() {
                for (j, seen) in reached.iter_mut().enumerate() {
                    let edge = if reverse { &self.excitation[i][j] } else { &self.excitation[j][i] };
                    if !*seen && edge.iter().any(|a| *a > 0.) {
                        *seen = true;
                        pending.push(j);
                    }
                }
            }
            reached.into_iter().all(|v| v)
        })
    }

    pub fn channel_index(&self, kind: EventKind) -> Option<usize> {
        self.channels.iter().position(|c| c.kind == kind)
    }

    pub fn has_excitation(&self) -> bool {
        self.excitation.iter().flatten().flatten().any(|&a| a > 0.)
    }


    pub fn packet_histogram(sizes: impl IntoIterator<Item = usize>) -> Result<Vec<(u64, u64)>> {
        let mut bins = BTreeMap::new();
        for k in sizes {
            if k == 0 { return Err("empty arrival packet".into()); }
            let n = bins.entry(k as u64).or_insert(0u64);
            *n = n.checked_add(1).ok_or("packet count overflow")?;
        }
        if bins.is_empty() { return Err("no covered packet sizes".into()); }
        Ok(bins.into_iter().collect())
    }

    pub fn packet_totals(&self) -> Result<(u64, u64)> {
        Self::histogram_totals(&self.packet_sizes)
    }

    pub(super) fn histogram_totals(bins: &[(u64, u64)]) -> Result<(u64, u64)> {
        let (mut last, mut packets, mut marks) = (0, 0u64, 0u64);
        for &(k, count) in bins {
            if k <= last || count == 0 { return Err("invalid packet histogram".into()); }
            last = k;
            packets = packets.checked_add(count).ok_or("packet count overflow")?;
            marks = k.checked_mul(count).and_then(|n| marks.checked_add(n)).ok_or("packet mass overflow")?;
        }
        if packets == 0 || marks > 1 << f64::MANTISSA_DIGITS {
            return Err("missing or inexact packet mass".into());
        }
        Ok((packets, marks))
    }

    pub fn packet_mean(&self) -> Result<f64> {
        let (packets, marks) = self.packet_totals()?;
        Ok(marks as f64 / packets as f64)
    }

    fn packet_upper(&self) -> Result<f64> {
        let (packets, marks) = self.packet_totals()?;
        let mean = marks as f64 / packets as f64;
        Ok(if marks % packets == 0 { mean } else { mean.next_up() })
    }


    /// Dimensions, domains and mark laws, and the certificate of the
    /// integrated dominating kernel under the acceptance rule of published
    /// laws (`StabilityWorkspace::certify`).
    pub fn validate(&self, margin: f64, iterations: usize) -> Result<()> {
        self.certified_weights(margin, iterations).map(drop)
    }

    pub(super) fn certified_weights(&self, margin: f64, iterations: usize) -> Result<Vec<f64>> {
        let mut workspace = StabilityWorkspace::default();
        self.integrate_into(&mut workspace)?;
        workspace.certify(margin, iterations)?;
        Ok(workspace.into_witness())
    }
    pub(super) fn validate_online(&self, weights: &[f64], workspace: &mut StabilityWorkspace) -> Result<()> {
        self.integrate_into(workspace)?;
        workspace.check_witness(weights)
    }

    fn integrate_into(&self, workspace: &mut StabilityWorkspace) -> Result<()> {
        let n = self.channels.len();
        if n == 0 || !(0.0..1.0).contains(&self.shared_direction)
            || !(self.book_exposure_seconds.is_finite() && self.book_exposure_seconds > 0.)
            || !self.book_refresh_hz.is_finite() || self.book_refresh_hz < 0.
            || self.mean_baseline.len() != n
            || self.mean_baseline.iter().any(|v| !v.is_finite() || *v < 0.)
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
        self.fill_integrated(workspace.matrix_mut(n), n)
    }
    /// The integrated kernel of an n-channel square tensor, row major.
    fn fill_integrated(&self, matrix: &mut [f64], n: usize) -> Result<()> {
        let k = self.packet_upper()?;
        for (target, row) in matrix.chunks_exact_mut(n).zip(&self.excitation) {
            for (entry, a) in target.iter_mut().zip(row) {
                *entry = nonnegative_product_upper(k, Self::integrated_entry(a)?)?;
            }
        }
        Ok(())
    }
    fn integrated_entry(a: &[f64]) -> Result<f64> {
        a.iter().try_fold(0.0, |sum, &v| nonnegative_add_upper(sum, v))
    }
    /// Upper enclosure of the integrated dominating kernel, not a rounded
    /// point estimate. The full excitation tensor must be covered by M2.
    pub fn integrated(&self) -> Result<Vec<Vec<f64>>> {
        let k = self.packet_upper()?;
        self.excitation
            .iter()
            .map(|r| r.iter().map(|a| nonnegative_product_upper(k, Self::integrated_entry(a)?)).collect())
            .collect()
    }
    /// The stationary mean memory E[h_jk] of the subcritical law with its
    /// covariates held at `features`: the mean rates solve
    /// Λ = μ(x) + B Λ with B_ej = E[K] Σ_k a_ejk E[g_j] (each event of channel j
    /// adds β_k g to h_jk, which decays at β_k, so E[h_jk] = Λ_j E[K] E[g_j]).
    /// This is an expectation, the initial condition of omitted
    /// prehistory, not a bound on any realization. Solved by Gaussian
    /// elimination with partial pivoting; a law whose mean rates are not
    /// finite and nonnegative (not subcritical under B) is refused.
    pub fn stationary_mean_memory(&self, features: &[f64]) -> Result<Vec<Vec<f64>>> {
        let n = self.channels.len();
        let mu = self.baseline(features)?;
        let k = self.packet_mean()?;
        let strength = self.channels.iter().map(|channel| channel.marks.mean_strength(channel.mark_scale).map(|g| g * k)).collect::<Result<Vec<f64>>>()?;
        // (I − B) Λ = μ.
        let mut matrix: Vec<Vec<f64>> = (0..n).map(|e| (0..n).map(|j| {
            let a: f64 = self.excitation[e][j].iter().sum();
            f64::from(u8::from(e == j)) - a * strength[j]
        }).collect()).collect();
        let mut rhs = mu;
        for column in 0..n {
            let pivot = (column..n).max_by(|&a, &b| matrix[a][column].abs().total_cmp(&matrix[b][column].abs()))
                .ok_or("empty Hawkes law")?;
            if !(matrix[pivot][column].abs() > 0.0) {
                return Err("the Hawkes law's mean rates are not determined (I − B singular)".into());
            }
            matrix.swap(column, pivot);
            rhs.swap(column, pivot);
            for row in column + 1..n {
                let factor = matrix[row][column] / matrix[column][column];
                for k in column..n {
                    matrix[row][k] -= factor * matrix[column][k];
                }
                rhs[row] -= factor * rhs[column];
            }
        }
        let mut rates = vec![0.0; n];
        for row in (0..n).rev() {
            let tail: f64 = (row + 1..n).map(|k| matrix[row][k] * rates[k]).sum();
            rates[row] = (rhs[row] - tail) / matrix[row][row];
        }
        if rates.iter().any(|rate| !(rate.is_finite() && *rate >= 0.0)) {
            return Err("the Hawkes law is not subcritical at its mean strength".into());
        }
        Ok(rates.iter().zip(&strength).map(|(rate, g)| vec![rate * g; self.beta.len()]).collect())
    }

    pub fn baseline(&self, features: &[f64]) -> Result<Vec<f64>> {
        self.check_baseline_features(features)?;
        self.channels
            .iter()
            .map(|channel| channel.baseline(features))
            .collect()
    }

    pub(super) fn check_baseline_features(&self, features: &[f64]) -> Result<()> {
        if features.len() != self.channels[0].weights.len()
            || features.iter().any(|v| !v.is_finite())
        {
            return Err("feature schema mismatch".into());
        }
        Ok(())
    }
}
/// The parts of a Hawkes law that define the meaning of its accumulated
/// memory. Changing an intensity coefficient does not change h, but changing
/// beta, event-channel order or g(q)'s scale requires causal reconstruction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryBasis {
    pub beta: Vec<f64>,
    pub channels: Vec<(EventKind, f64)>,
}
impl MemoryBasis {
    fn of(p: &Parameters) -> Self {
        Self {
            beta: p.beta.clone(),
            channels: p.channels.iter().map(|c| (c.kind, c.mark_scale)).collect(),
        }
    }
    fn matches(&self, p: &Parameters) -> bool {
        self.beta == p.beta
            && self.channels.len() == p.channels.len()
            && self
                .channels
                .iter()
                .zip(&p.channels)
                .all(|((kind, scale), c)| *kind == c.kind && *scale == c.mark_scale)
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    pub time: f64,
    pub h: Vec<Vec<f64>>,
    /// Required on restoration; dimension equality alone is not compatibility.
    pub basis: MemoryBasis,
}
impl Memory {
    pub fn validate(&self, p: &Parameters) -> Result<()> {
        if !self.time.is_finite() {
            return Err("nonfinite Hawkes memory time".into());
        }
        if !self.basis.matches(p) {
            return Err("Hawkes memory basis differs from the supplied decay or marked channels".into());
        }
        Self::validate_coordinates(p, &self.h)
    }

    pub fn empty(p: &Parameters, time: f64) -> Result<Self> {
        Self::from_state(p, time, vec![vec![0.0; p.beta.len()]; p.channels.len()])
    }
    /// Bind coordinates to the already validated model that produced them.
    /// Validate the original basis before using existing coordinates;
    /// calling this constructor with a new beta is not a migration proof.
    pub fn from_state(p: &Parameters, time: f64, h: Vec<Vec<f64>>) -> Result<Self> {
        let memory = Self {
            time,
            h,
            basis: MemoryBasis::of(p),
        };
        memory.validate(p)?;
        Ok(memory)
    }
    /// Add the conditional mean before a fixed observation origin.
    /// Leave the observed component untouched for subsequent recursion.
    pub fn with_decayed_prior(&self, p: &Parameters, origin: f64, prior: &[Vec<f64>]) -> Result<Self> {
        self.validate(p)?;
        Self::validate_coordinates(p, prior)?;
        let age = self.time - origin;
        if !age.is_finite() || age < 0.0 {
            return Err("invalid Hawkes prehistory origin".into());
        }
        let mut result = self.clone();
        for (k, beta) in p.beta.iter().enumerate() {
            let decay = (-beta * age).exp();
            for (row, means) in result.h.iter_mut().zip(prior) {
                row[k] += means[k] * decay;
            }
        }
        result.validate(p)?;
        Ok(result)
    }

    pub(crate) fn check_advance(&self, p: &Parameters, time: f64) -> Result<()> {
        self.validate(p)?;
        self.check_advance_time(time)
    }

    pub(crate) fn check_advance_time(&self, time: f64) -> Result<()> {
        if !time.is_finite() || time < self.time {
            return Err(format!("invalid Hawkes advance from {} to {time} seconds", self.time));
        }
        Ok(())
    }

    pub fn advance(&mut self, p: &Parameters, time: f64) -> Result<()> {
        self.check_advance(p, time)?;
        let dt = time - self.time;
        self.apply_decay(time, p.beta.iter().map(|beta| (-beta * dt).exp()));
        Ok(())
    }

    fn apply_decay(&mut self, end: f64, decay: impl Iterator<Item = f64>) {
        for (basis, factor) in decay.enumerate() {
            for channel in &mut self.h {
                channel[basis] *= factor;
            }
        }
        self.time = end;
    }
    pub fn rates(&self, p: &Parameters, features: &[f64]) -> Result<Vec<f64>> {
        let baseline = p.baseline(features)?;
        self.validate(p)?;
        Self::excited_rates(p, &self.h, baseline)
    }
    /// The checks `from_state(p, 0.0, h)` makes on coordinates bound to the
    /// basis of `p`, without building that basis.
    pub fn validate_coordinates(p: &Parameters, h: &[Vec<f64>]) -> Result<()> {
        if p.beta.is_empty() || p.beta.iter().any(|b| !b.is_finite() || *b <= 0.0) {
            return Err("invalid Hawkes decay basis".into());
        }
        if h.len() != p.channels.len() {
            return Err("Hawkes memory channel count differs from the fitted law".into());
        }
        for (channel, row) in h.iter().enumerate() {
            if row.len() != p.beta.len() {
                return Err(format!("Hawkes channel {channel} has the wrong decay dimension"));
            }
            if let Some(k) = row.iter().position(|v| !v.is_finite() || *v < 0.0) {
                return Err(format!("invalid Hawkes coordinate at channel {channel}, decay {k}"));
            }
        }
        Ok(())
    }
    pub(crate) fn excited_rates(p: &Parameters, h: &[Vec<f64>], mut out: Vec<f64>) -> Result<Vec<f64>> {
        if out.len() != p.channels.len() {
            return Err("baseline channel dimension differs from the intensity law".into());
        }
        for (e, row) in p.excitation.iter().enumerate() {
            out[e] = Self::integrate_row(h, row, |_| 1.0, out[e]);
        }
        if out.iter().any(|v| !v.is_finite() || *v < 0.0) {
            return Err("intensity overflow".into());
        }
        Ok(out)
    }
    /// Endpoint multiplier and compensator integral for a frozen interval.
    /// Keep expm1 for short intervals where 1 - exp would lose precision.
    pub(super) fn decay_pair(beta: f64, elapsed: f64) -> (f64, f64) {
        let exponent = -beta * elapsed;
        (exponent.exp(), -exponent.exp_m1() / beta)
    }

    pub(super) fn integrate_excitation(
        &self,
        row: &[Vec<f64>],
        integral: impl Fn(usize) -> f64,
        value: f64,
    ) -> f64 {
        Self::integrate_row(&self.h, row, integral, value)
    }

    fn integrate_row(
        h: &[Vec<f64>], row: &[Vec<f64>], integral: impl Fn(usize) -> f64, mut value: f64,
    ) -> f64 {
        for (j, a) in row.iter().enumerate() {
            for (k, x) in a.iter().enumerate() {
                value += x * (h[j][k] * integral(k));
            }
        }
        value
    }

    fn integrate_channels(
        p: &Parameters, h: &[Vec<f64>], dt: f64, baseline: &mut [f64], integral: impl Fn(usize) -> f64,
    ) -> Result<()> {
        for (value, row) in baseline.iter_mut().zip(&p.excitation) {
            *value = Self::integrate_row(h, row, &integral, *value * dt);
            if !value.is_finite() {
                return Err("integrated intensity overflow".into());
            }
        }
        Ok(())
    }

    /// Use the same interval for the left-state compensator and the
    /// endpoint memory. Compute exp and expm1 once per decay basis.
    pub(super) fn compensate_and_advance(
        &mut self,
        p: &Parameters,
        end: f64,
        baseline: &mut [f64],
    ) -> Result<()> {
        self.validate(p)?;
        if !end.is_finite() || end < self.time || baseline.len() != p.channels.len() {
            return Err("invalid exposure interval".into());
        }
        let dt = end - self.time;
        let factors: Vec<_> = p.beta.iter().map(|&beta| Self::decay_pair(beta, dt)).collect();
        Self::integrate_channels(p, &self.h, dt, baseline, |basis| factors[basis].1)?;
        self.apply_decay(end, factors.into_iter().map(|(decay, _)| decay));
        Ok(())
    }

    pub fn excite(&mut self, p: &Parameters, event: usize, mark: &Mark) -> Result<()> {
        self.validate(p)?;
        let c = p.channels.get(event).ok_or("unknown event channel")?;
        self.add_excitation(p, event, c.excitation_strength(mark.quantity)?)
    }

    fn add_excitation(&mut self, p: &Parameters, channel: usize, gain: f64) -> Result<()> {
        for (h, beta) in self.h[channel].iter_mut().zip(&p.beta) {
            *h += beta * gain;
            if !h.is_finite() {
                return Err("memory overflow".into());
            }
        }
        Ok(())
    }
}

pub(super) struct ExactEvent {
    pub time: f64,
    pub channel: usize,
    pub mark: Mark,
}
/// Memory at `origin` conditional on the recorded pre-window history:
///   h_jk(origin) = sum_{t_i < origin, channel j} beta_k g_i exp(-beta_k (origin - t_i)).
/// `warmup` events only excite; they never enter the likelihood. History before
/// the first warm-up record is still omitted; its contribution to h decays as
/// exp(-beta_min * (origin - first warm-up time)), so the warm-up must span
/// many 1/beta_min (or the window must genuinely start from rest).
fn warmed_memory<'a>(
    p: &Parameters,
    origin: f64,
    warmup: impl IntoIterator<Item = &'a ExactEvent>,
) -> Result<Memory> {
    let mut warmup = warmup.into_iter().peekable();
    let start = warmup.peek().map_or(origin, |event| event.time);
    let mut memory = Memory::empty(p, start)?;
    for e in warmup {
        if !e.time.is_finite() || e.time < memory.time || e.time >= origin {
            return Err("warm-up events must be ordered and strictly before the window".into());
        }
        memory.advance(p, e.time)?;
        memory.excite(p, e.channel, &e.mark)?;
    }
    memory.advance(p, origin)?;
    Ok(memory)
}

/// Per-channel support is the physical external quantity by signed tick offset
/// (cancellations) or the legal-offset indicator (additions, quantity bound
/// i64::MAX on a legal offset, 0 otherwise). None denotes the original
/// unbounded law and is forbidden for cancellation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkContext {
    pub bounds: Vec<Option<BTreeMap<i64, i64>>>,
}
impl MarkContext {
    pub(super) fn support_masses(&self, p: &Parameters) -> Result<Vec<f64>> {
        if self.bounds.len() != p.channels.len() {
            return Err("mark context dimensions".into());
        }
        self.bounds
            .iter()
            .zip(&p.channels)
            .map(|(bound, c)| match (bound, c.kind) {
                (
                    Some(b),
                    EventKind::RemoveBid
                    | EventKind::RemoveAsk
                    | EventKind::AddBid
                    | EventKind::AddAsk,
                ) => c.marks.bounded_mass(b),
                (None, EventKind::RemoveBid | EventKind::RemoveAsk) => {
                    Err("cancellation requires physical mark context".into())
                }
                // An addition without book context asserts that every offset
                // of its law is legal (e.g. joining the best quote only).
                (None, _) => Ok(1.0),
                (Some(_), _) => Err("unexpected bounded mark channel".into()),
            })
            .collect()
    }
    pub(super) fn supported_log_probability(
        &self,
        p: &Parameters,
        channel: usize,
        mark: &Mark,
        support_masses: &[f64],
    ) -> Result<f64> {
        let law = &p.channels.get(channel).ok_or("unknown mark channel")?.marks;
        let mass = support_masses[channel];
        if mass == 0.0
            || self.bounds[channel].as_ref().is_some_and(|bounds| {
                mark.quantity <= 0 || mark.quantity > bounds.get(&mark.offset).copied().unwrap_or(0)
            })
        {
            return Ok(f64::NEG_INFINITY);
        }
        Ok(law.log_probability(mark) - mass.ln())
    }

}
