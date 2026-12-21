pub mod batch;
pub mod packet;
use super::numeric::{StabilityWorkspace, nonnegative_add_upper, nonnegative_product_upper, positive_mass_of, sigmoid_pair};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
#[serde(deny_unknown_fields)]
pub struct MarkLaw {
    pub bins: Vec<MarkBin>,
    /// Open scoring class. Physical moments use only observed quantities.
    pub tail_start: i64,
    pub tail_probability: f64,
    pub tail_offset: i64,
    pub fit_events: f64,
    pub quantities: BTreeMap<i64, f64>,
}
impl MarkLaw {
    /// Compare the declared mark categories independently of fitted probabilities.
    pub fn same_support(&self, other: &Self) -> bool {
        self.tail_start == other.tail_start
            && self.tail_offset == other.tail_offset
            && self.bins.len() == other.bins.len()
            && self
                .bins
                .iter()
                .zip(&other.bins)
                .all(|(a, b)| (a.lower, a.upper, a.offset) == (b.lower, b.upper, b.offset))
    }
    pub fn validate(&self) -> Result<()> {
        if self.tail_start <= 0
            || !(self.fit_events.is_finite() && self.fit_events > 0.0)
            || self.tail_offset != 0
            || self.bins.iter().any(|b| b.offset != 0)
            || self.quantities.keys().any(|q| *q <= 0)
            || (positive_mass_of(self.quantities.values().copied())? - 1.).abs() > 1e-10
        {
            return Err("invalid empirical mark support".into());
        }
        let mut weights = vec![0.; self.bins.len() + 1];
        for (&q, &w) in &self.quantities {
            let k = if q >= self.tail_start {
                self.bins.len()
            } else {
                self.bin_index(0, q).ok_or("unclassified size")?
            };
            weights[k] += w;
        }
        if weights
            .iter()
            .zip(
                self.bins
                    .iter()
                    .map(|b| b.probability)
                    .chain([self.tail_probability]),
            )
            .any(|(w, p)| (w - p).abs() > 1e-10)
        {
            return Err("inconsistent size classes".into());
        }
        for (i, b) in self.bins.iter().enumerate() {
            if b.lower <= 0
                || b.upper < b.lower
                || b.upper >= self.tail_start
                || (i > 0
                    && (self.bins[i - 1].offset, self.bins[i - 1].upper) >= (b.offset, b.lower))
            {
                return Err("overlapping/invalid mark bins".into());
            }
        }
        let mass =
            std::iter::once(self.tail_probability).chain(self.bins.iter().map(|b| b.probability));
        if (positive_mass_of(mass)? - 1.0).abs() > 1e-10 {
            return Err("mark law is not normalized".into());
        }
        Ok(())
    }
    /// Validated finite bins are ordered by offset, then quantity.
    pub fn bin_index(&self, offset: i64, quantity: i64) -> Option<usize> {
        let i = self
            .bins
            .partition_point(|b| (b.offset, b.upper) < (offset, quantity));
        self.bins
            .get(i)
            .filter(|b| b.offset == offset && b.lower <= quantity)
            .map(|_| i)
    }

    pub fn log_category_probability(&self, mark: &Mark) -> f64 {
        if mark.offset == self.tail_offset && mark.quantity >= self.tail_start {
            self.tail_probability.ln()
        } else {
            self.bin_index(mark.offset, mark.quantity)
                .map_or(f64::NEG_INFINITY, |j| self.bins[j].probability.ln())
        }
    }
    pub fn quantity_interval_mass(
        &self,
        offset: i64,
        lower: i64,
        upper: Option<i64>,
    ) -> Result<f64> {
        if lower < 1 || upper.is_some_and(|h| h < lower) {
            return Err("invalid quantity interval".into());
        }
        if offset != 0 {
            return Ok(0.);
        }
        Ok(self
            .quantities
            .range(lower..=upper.unwrap_or(i64::MAX))
            .map(|(_, p)| *p)
            .sum())
    }
    pub fn mean_lots(&self) -> Result<f64> {
        let m = self
            .quantities
            .iter()
            .map(|(&q, p)| q as f64 * p)
            .sum::<f64>();
        if m.is_finite() && m > 0. {
            Ok(m)
        } else {
            Err("invalid size mean".into())
        }
    }
    pub(super) fn strength_risk(&self, s: f64) -> Result<(f64, f64)> {
        let mean = self.mean_strength(s)?;
        let (mut v, mut slope) = (0., 0.);
        for (&q, p) in &self.quantities {
            let g = q as f64 / (q as f64 + s);
            v += p * (g - mean).powi(2);
            slope -= p * g * (1. - g);
        }
        Ok((v / self.fit_events, slope))
    }
    pub fn mean_strength(&self, s: f64) -> Result<f64> {
        if !(s > 0. && s.is_finite()) {
            return Err("invalid mark scale".into());
        }
        Ok(self
            .quantities
            .iter()
            .map(|(&q, p)| p * (q as f64 / (q as f64 + s)))
            .sum())
    }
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

    pub fn ladder_index(self)->Option<usize>{
        let (tick,offset)=match self{
            Self::ConsumeAsk=>(0,0),Self::ConsumeBid=>(0,1),
            Self::TradeAt{bid,ticks}=>(ticks,usize::from(bid)),
            Self::NetDepth{bid,ticks,increase}=>(ticks,2+2*usize::from(bid)+usize::from(!increase)),
            _=>return None,
        };
        usize::try_from(tick).ok()?.checked_mul(6)?.checked_add(offset)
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


/// Time-weighted empirical Dirichlet energy of the external imbalance.
#[derive(Default, Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ImbalanceMemory {
    mean: f64,
    centered: f64,
    variation: f64,
}

impl ImbalanceMemory {
    pub(crate) fn observe(&mut self, held: f64, next: f64, dt: f64, retained: f64, decay: f64) {
        let delta = held - self.mean;
        self.mean += delta * (dt / (retained + dt));
        self.centered = self.centered * decay + delta.powi(2) * (retained / (retained + dt)) * dt;
        self.variation = self.variation * decay + (next-held).powi(2);
    }

    pub fn rate(&self) -> Result<f64> {
        let rate = self.variation / (2. * self.centered);
        if self.mean.abs() <= 1. && rate.is_finite() && rate > 0. { Ok(rate) }
        else { Err("no measured imbalance relaxation".into()) }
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
    /// Covered book exposure, imbalance relaxation and time-weighted baseline rates.
    pub book_exposure_seconds: f64,
    pub imbalance_memory: ImbalanceMemory,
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
    pub fn scored_ladder(&self, events: impl ExactSizeIterator<Item=u64>) -> bool {
        if events.len() != self.channels.len() { return false; }
        let mut observed = [false; 2];
        for (c, n) in self.channels.iter().zip(events) {
            if let Some(i) = c.kind.trade_direction() { observed[i] |= n > 0; }
        }
        observed == [true, true]
    }

    /// Per-target L2 displacement from the accepted batch seed in physical A.
    pub fn excitation_changes(&self,seed:&Self)->Vec<f64> {
        if seed.beta!=self.beta || seed.channels.len()!=self.channels.len()
            || seed.excitation.len()!=self.excitation.len()
            || self.channels.iter().zip(&seed.channels).any(|(a,b)| a.kind != b.kind)
            || self.excitation.iter().zip(&seed.excitation).any(|(row,base)|
                row.len()!=base.len() || row.iter().zip(base).any(|(a,b)|a.len()!=b.len()))
        {return Vec::new();}
        self.excitation.iter().zip(&seed.excitation).map(|(row,base)| {
            row.iter().flatten().zip(base.iter().flatten()).fold(0_f64,|norm,(x,y)|norm.hypot(x-y))
        }).collect()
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

    pub(super) fn packet_upper(&self) -> Result<f64> {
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
        self.integrate_into(&mut workspace, true)?;
        workspace.certify(margin, iterations)?;
        Ok(workspace.into_witness())
    }
    /// The online step validates each mark law where it changes it, and
    /// backtracking moves coefficients only. Reading every observed
    /// quantity of every channel again on each trial proved nothing new.
    pub(super) fn validate_online(&self, weights: &[f64], workspace: &mut StabilityWorkspace) -> Result<()> {
        self.integrate_into(workspace, false)?;
        workspace.check_witness(weights)
    }

    fn integrate_into(&self, workspace: &mut StabilityWorkspace, marks: bool) -> Result<()> {
        let n = self.channels.len();
        if n == 0 || !(0.0..1.0).contains(&self.shared_direction)
            || !(self.book_exposure_seconds.is_finite() && self.book_exposure_seconds > 0.)
            || self.mean_baseline.len() != n
            || self.mean_baseline.iter().any(|v| !v.is_finite() || *v < 0.)
            || self.beta.is_empty()
            || self.beta.iter().any(|b| !b.is_finite() || *b <= 0.0)
            || self.excitation.len() != n
            || self.channels[0].weights.is_empty()
        {
            return Err("invalid Hawkes dimensions".into());
        }
        let book_features = self.joint_support();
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
            // Both fit searches call this on trial parameters. The production
            // book covariate is signed imbalance in [-1,1]. Check the exact
            // minimum before admission, even if the opposite book has not
            // occurred in the fit. No synthetic rate is inserted at scoring.
            if book_features && let [intercept, imbalance] = c.weights.as_slice() {
                let lower = intercept - imbalance.abs();
                if c.cap * sigmoid_pair(lower).0 == 0. {
                    return Err(format!("unrepresentable book baseline at eta={lower}"));
                }
            }
            if marks { c.marks.validate()?; }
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
        let (rates, strength, _) = self.stationary_components(self.baseline(features)?)?;
        Ok(rates.iter().zip(&strength).map(|(rate, g)| vec![rate * g; self.beta.len()]).collect())
    }

    /// The conditional response operator relaxes the baseline towards the
    /// measured mean, so this is its long-run mark rate, not packet rate.
    pub(crate) fn stationary_mark_rates(&self) -> Result<Vec<f64>> {
        let (mut rates, _, k) = self.stationary_components(self.mean_baseline.clone())?;
        for r in &mut rates { *r *= k; }
        Ok(rates)
    }

    fn stationary_components(&self, mu: Vec<f64>) -> Result<(Vec<f64>, Vec<f64>, f64)> {
        let (rates, strength, k) = self.stationary_solve(mu, false)?;
        if rates.iter().any(|v| *v < 0.) {
            return Err("the Hawkes law is not subcritical at its mean strength".into());
        }
        Ok((rates, strength, k))
    }

    pub(crate) fn stationary_adjoint(&self, jumps: Vec<f64>) -> Result<Vec<f64>> {
        Ok(self.stationary_solve(jumps, true)?.0)
    }

    fn stationary_solve(&self, mu: Vec<f64>, transpose: bool) -> Result<(Vec<f64>, Vec<f64>, f64)> {
        let n = self.channels.len();
        if mu.len() != n { return Err("invalid stationary baseline dimension".into()); }
        let k = self.packet_mean()?;
        let strength = self.channels.iter().map(|channel| channel.marks.mean_strength(channel.mark_scale).map(|g| g * k)).collect::<Result<Vec<f64>>>()?;
        // (I − B) Λ = μ.
        let mut matrix: Vec<Vec<f64>> = (0..n).map(|e| (0..n).map(|j| {
            let (e,j) = if transpose { (j,e) } else { (e,j) };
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
        if rates.iter().any(|rate| !rate.is_finite()) {
            return Err("the Hawkes law is not subcritical at its mean strength".into());
        }
        Ok((rates, strength, k))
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
        if let Some(bounds)=&self.bounds[channel]{
            let hi=bounds[&mark.offset];
            let (lo,end)=if mark.quantity>=law.tail_start{(law.tail_start,hi)}else{
              let b=&law.bins[law.bin_index(mark.offset,mark.quantity).ok_or("invalid category")?];(b.lower,b.upper.min(hi))};
            return Ok(law.quantity_interval_mass(mark.offset,lo,Some(end))?.ln()-mass.ln())
        }
        Ok(law.log_category_probability(mark))
    }

}

#[test]
fn support_counters_follow_the_canonical_ladder() {
    for (index, kind) in EventKind::ladder(8).enumerate() {
        assert_eq!(kind.ladder_index(), Some(index));
    }
}

#[test]
fn candidate_must_price_both_imbalance_endpoints() {
    let mut p = crate::joint::response::conditional_flow_tests::parameters();
    let prototype = p.channels[0].clone();
    p.channels = EventKind::ladder(0).map(|kind| Channel {kind, ..prototype.clone()}).collect();
    p.beta = vec![1.,2.];
    p.excitation = vec![vec![vec![0.;2];6];6];
    p.mean_baseline = vec![2.;6];
    assert!(p.joint_support());
    for sign in [-1., 1.] {
        p.channels[0].weights = vec![0., sign * 7000.458962693511];
        assert!(p.validate(0.,10000).unwrap_err().contains("unrepresentable book baseline"));
        p.channels[0].weights = vec![0., sign * 40.];
        p.validate(0.,10000).unwrap();
    }
}

#[test]
fn equal_refresh_rates_need_not_have_equal_information_decay() {
    let rate = |path: &[f64]| {
        let mut p = ImbalanceMemory::default();
        assert!(p.rate().is_err());
        for (i, z) in path.windows(2).enumerate() {
            p.observe(z[0], z[1], 0.01, i as f64 * 0.01, 1.);
        }
        p.rate().unwrap()
    };
    let invalid = ImbalanceMemory { mean: 2., variation: 1., centered: 1. };
    assert!(invalid.rate().is_err());
    let slow = rate(&[-1., -0.9, 0.9, 1., -1.]);
    let fast = rate(&[-1., 0.9, -0.9, 1., -1.]);
    assert!(slow < fast);
    assert_ne!(slow, 100.);
    assert_ne!(fast, 100.);
}
