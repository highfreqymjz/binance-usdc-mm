//! Prospective diagnostics of external displayed depth.
use super::*;
use mm_core::control::{interval::Interval, model::SweepCostSupport};

/// Time-weighted public law of the displayed depth an authorized reduction
/// sweeps (#407 K4/K6 terminal disposal, final design §5.2 已授权处置 with
/// its real fills, fees and depth, §6.3 forgetting from the prospective
/// error).
///
/// Observed on every committed record from the public book less own
/// displayed quantity (what a reduction can take): for each reducing side,
/// the whole lots D displayed inside the covered book (counted up to the
/// tracked maximum K, the last cell holding D ≥ K) and the distance from
/// the mid of each lot j ≤ D, ticks (lot j's own average price over the
/// atoms it spans). Each standing profile is credited for the time it
/// stood, discounted by exp(−κ·age):
///   P(D = d) = m_d / Σ m, with m_d the discounted seconds in the cell.
/// Retain outward sweep-cost bounds for partial fills and for each covered
/// prefix. Cost supports take linear memory and never turn censored depths
/// into cost observations for larger sweeps. Each profile credit is O(D).
///
/// Storage. Every sum is kept relative to the reference time t₀
/// (`scale_ns`): the discounted value is stored × exp(−κ(t − t₀)), and a
/// credit at time u (integrated over the entire sojourn) is stored with
/// weight exp(κ(u − t₀)). `age[d]` = Σ (t₀ − u)·weight of the same credits,
/// so the mass-weighted age of the cell at t is (t − t₀) + age/m and its
/// κ-derivative is ∂m_d/∂κ = −exp(−κ(t − t₀))·((t − t₀)·m_d + age[d]).
/// Changing κ, and keeping the stored factors in binary64 range, folds
/// exp(−κ(t − t₀)) into the sums and moves t₀ to t.
///
/// Forgetting κ (1/s), learned from the prospective error at the horizon
/// the law serves. At a record that finds no forecast outstanding for a
/// side and a published control, the law at that record is frozen as the
/// forecast of the side's D at the control's operating end T (the moment
/// the disposal sweeps). At the first record at or after T it is scored
/// with the profile that stood at T: log-score ℓ = ln p_D, κ-score
/// s = (∂p_D/∂κ)/p_D, Fisher curvature h = Σ_d (∂p_d/∂κ)²/p_d. With
/// H' = exp(−κΔ)H + h (Δ the time since the previous score) the step is
/// Newton on that curvature in the trust region of the retained mass's
/// mean age τ, as for the market estimator (`joint::online::Forgetting`):
///   κ' = max(0, κ + clamp(s/H', −1/τ, 1/τ)).
/// One forecast per side is outstanding at a time, so the forecasts are
/// spaced by the horizon they test. The same scores measure the declared
/// independence of the disposal book from the cut's book: `persisted` counts
/// the scored forecasts whose D at T equalled the D standing at the freeze,
/// beside the law's own mean probability of the realized D.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExitDepthLaw {
    /// (tick atoms, lot atoms) of the sums.
    basis: Option<(i64, i64)>,
    /// K, the lots tracked: the cells are d = 0..=K, the last one D ≥ K.
    tracked: usize,
    /// The lots the funded continuation needs tracked (`require`, applied
    /// to these observing statistics by the host); None before the first
    /// solve, when nothing is observed.
    needed: Option<usize>,
    sides: [DepthSide; 2],
    /// Censoring per reducing side [sell, buy]: profiles not taken while a
    /// level they walk (or the mid's) was ambiguous between own and
    /// external quantity, and forecasts that came due with no profile to
    /// score.
    censored: ExitCensoring,
    /// κ, 1/s.
    rate: f64,
    /// Discounted Fisher information of the forward score along κ (s²).
    rate_information: f64,
    last_scored_ns: Option<u64>,
    scale_ns: u64,
    /// The profile standing since the last record (not saved: a resumed law
    /// starts crediting at the next record).
    #[serde(skip)]
    standing: Option<Standing>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DepthSide {
    seconds: Vec<f64>,
    age: Vec<f64>,
    cost_support: Option<SweepCostSupport>,
    forecast: Option<DepthForecast>,
    score: DepthScore,
}

impl DepthSide {
    // Change cohorts only on the first positive-duration observation at
    // the new resolution. Samples capped at the old K cannot identify
    // any depth beyond it. Keeping only the old exact cells would also
    // select on depth. Preserve the forecast and its forward scores.
    fn admit_width(&mut self, tracked: usize) -> bool {
        let cells = tracked + 1;
        if self.seconds.len() == cells { return true; }
        let mut seconds = Vec::new();
        let mut age = Vec::new();
        let mut covered = Vec::new();
        let mut partial = Vec::new();
        if seconds.try_reserve_exact(cells).is_err() || age.try_reserve_exact(cells).is_err()
            || covered.try_reserve_exact(cells).is_err() || partial.try_reserve_exact(cells).is_err()
        { return false; }
        seconds.resize(cells, 0.0);
        age.resize(cells, 0.0);
        covered.resize(cells, None);
        partial.resize(cells, None);
        self.seconds = seconds;
        self.age = age;
        self.cost_support = Some(SweepCostSupport { covered, partial, maximum_request_lots: tracked });
        true
    }

    /// Credit one standing profile (its prefix sums, counted up to
    /// `counted_to` lots) with `weight` stored seconds and `age`.
    fn credit(&mut self, prefix: &[Interval], counted_to: usize, weight: f64, age: f64) {
        let d = prefix.len();
        if let Some(support) = &mut self.cost_support {
            for (cost, cell) in prefix.iter().zip(&mut support.covered[1..]) {
                *cell = Some(cell.map_or(*cost, |previous| previous.hull(*cost)));
            }
            if d < counted_to && let Some(cost) = prefix.last() {
                let cell = &mut support.partial[d];
                *cell = Some(cell.map_or(*cost, |previous| previous.hull(*cost)));
            }
        }
        self.credit_time(d, weight, age);
    }

    fn credit_time(&mut self, d: usize, weight: f64, age: f64) {
        self.seconds[d] += weight;
        self.age[d] += age;
    }
}

/// The law of one side frozen at a record, for its D at `target_ns`.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DepthForecast {
    target_ns: u64,
    /// p_d and ∂p_d/∂κ at the freeze.
    probability: Vec<f64>,
    derivative: Vec<f64>,
    /// D standing at the freeze.
    standing_lots: usize,
}

/// Prospective scores of one side's frozen forecasts.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DepthScore {
    pub scored: u64,
    /// Realized D the frozen law gave no mass (its log-score is −∞).
    pub impossible: u64,
    /// Σ ln p_D over the scored forecasts with p_D > 0.
    pub log_score: f64,
    /// Σ p_D: the law's mean probability of the realized D, times `scored`.
    pub probability: f64,
    /// Forecasts whose realized D equalled the D standing at the freeze.
    pub persisted: u64,
}

/// The disposal depth law's censoring (`ExitDepthLaw::censored`).
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExitCensoring {
    /// New standing profiles not taken: a level was ambiguous.
    pub ambiguous: [u64; 2],
    /// Forecasts at T dropped unscored: no profile stood at T.
    pub unscored: [u64; 2],
    pub width_changes: [u64; 2],
    pub allocation_refusals: u64,
    pub budget_limited_records: u64,
    pub unchanged_prefix_updates: u64,
    pub requested_lots: usize,
    pub admitted_lots: usize,
    pub measured_lots: [Option<usize>; 2],
}

#[derive(Clone)]
struct Standing {
    since_ns: u64,
    book: (u64, u64, Option<(i64, i64)>),
    /// Cost support was already incorporated for this unchanged profile.
    credited: bool,
    own: std::collections::BTreeMap<(i64, i64), i128>,
    /// The own quantity certainly displayed (the lower bound): where it
    /// differs from `own` a level is ambiguous.
    certain: std::collections::BTreeMap<(i64, i64), i128>,
    /// K the profiles were counted up to.
    tracked: usize,
    /// Per side: prefix sums Σ_{j≤m} dist_j, m = 1..=D; None while the side
    /// is not covered.
    profiles: [Option<Vec<Interval>>; 2],
}

/// Largest exponent κ(t − t₀) kept before folding (binary64 range).
const MAXIMUM_SCALE_EXPONENT: f64 = 600.0;

impl ExitDepthLaw {
    /// Seconds from t₀ to `ns`.
    fn offset(&self, ns: u64) -> f64 {
        (i128::from(ns) - i128::from(self.scale_ns)) as f64 / 1e9
    }

    /// Fold exp(−κ(now − t₀)) into the stored sums and move t₀ to now.
    fn fold(&mut self, now: u64) {
        let delta = self.offset(now);
        if delta <= 0.0 {
            return;
        }
        let factor = (-self.rate * delta).exp();
        for side in &mut self.sides {
            for (mass, age) in side.seconds.iter_mut().zip(&mut side.age) {
                *age = factor * (*age + delta * *mass);
                *mass *= factor;
            }
        }
        self.scale_ns = now;
    }

    /// The common exp(-κΔ) and its log derivative cancel under
    /// normalization. Avoid multiplying by it before forming ratios.
    fn law(side: &DepthSide) -> Option<(Vec<f64>, Vec<f64>)> {
        let total: f64 = side.seconds.iter().sum();
        if !(total > 0.0 && total.is_finite()) {
            return None;
        }
        let age_mean = side.age.iter().sum::<f64>() / total;
        let probability: Vec<f64> = side.seconds.iter().map(|mass| mass / total).collect();
        let derivative: Vec<f64> = probability.iter().zip(&side.age)
            .map(|(p, age)| p * age_mean - age / total).collect();
        derivative.iter().all(|x| x.is_finite()).then_some((probability, derivative))
    }

    /// The law as the Core reads it (`DisposalDepthLaw`): each covered
    /// side's P(D = d) and sweep costs over the stored mass (the common
    /// discount factor cancels in every ratio).
    pub(super) fn published(&self) -> Option<mm_core::control::model::DisposalDepthLaw> {
        let (tick_atoms, lot_atoms) = self.basis?;
        let sides = std::array::from_fn(|index| {
            let side = &self.sides[index];
            let total: f64 = side.seconds.iter().sum();
            if !(total > 0.0 && total.is_finite()) {
                return None;
            }
            mm_core::control::model::DisposalDepthSide::new(
                side.seconds.iter().map(|mass| mass / total).collect(),
                side.cost_support.clone()?,
            ).ok()
        });
        let law = mm_core::control::model::DisposalDepthLaw {
            tick_atoms, lot_atoms, sides, forgetting_per_second: self.rate,
        };
        law.validate().ok().map(|()| law)
    }

    pub(super) fn score(&self) -> [DepthScore; 2] {
        [self.sides[0].score, self.sides[1].score]
    }

    pub(super) fn censored(&self) -> ExitCensoring {
        ExitCensoring {
            requested_lots: self.needed.unwrap_or(0),
            admitted_lots: self.tracked,
            measured_lots: self.sides.each_ref().map(|side| side.seconds.len().checked_sub(1)),
            ..self.censored
        }
    }

    pub(super) fn rate(&self) -> f64 {
        self.rate
    }

    /// Whether the depth observed since refutes what a solve reads of the
    /// `published` law: its units, the sides it covers and the sweeps it
    /// plans for the lots funded now (`needed` only grows, so it can exceed
    /// them). The time shares behind them move with every credited profile
    /// and ask for nothing by themselves.
    pub(super) fn refutes(
        &self, published: Option<&mm_core::control::model::DisposalDepthLaw>, funded_lots: Option<u64>,
    ) -> bool {
        let read = |law: &mm_core::control::model::DisposalDepthLaw|
            (law.tick_atoms, law.lot_atoms, law.sides.each_ref().map(Option::is_some),
                funded_lots.map(|lots| law.rounds(lots)));
        self.published().as_ref().map(read) != published.map(read)
    }

    /// Track the largest funded |q|, subject to the committed allowance.
    /// Side distributions change resolution on actual exposure.
    pub(super) fn require(&mut self, lots: usize) {
        self.needed = Some(self.needed.map_or(lots, |needed| needed.max(lots)));
    }

    /// Reserve room in the committed calibration allowance for both
    /// sides, old and new mass/cost tables, profiles, frozen forecasts
    /// and temporary work vectors. No allocation uses uncapped funded K.
    fn capacity(budget: usize) -> Option<usize> {
        let table = 2 * size_of::<f64>() + 2 * size_of::<Option<Interval>>();
        let per_side = 2 * table + 2 * size_of::<Interval>() + 5 * size_of::<f64>();
        (budget / (2 * per_side)).checked_sub(1)
    }



    /// A smaller prefix is identifiable exactly: all mass at or beyond
    /// the new K belongs to its last cell. No tail-shape assumption.
    pub(super) fn trim(&mut self, budget: usize) {
        let limit = Self::capacity(budget);
        if limit.is_some_and(|k| k >= self.tracked)
            || (limit.is_none() && self.tracked == 0 && self.sides.iter().all(|s| s.seconds.is_empty()))
        { return; }
        self.interrupt();
        self.tracked = limit.unwrap_or(0);
        let cells = limit.map_or(0, |k| k + 1);
        for side in &mut self.sides {
            if side.seconds.len() <= cells { continue; }
            for values in [&mut side.seconds, &mut side.age] {
                if let Some(k) = limit { values[k] = values[k..].iter().sum(); }
                values.truncate(cells);
                values.shrink_to_fit();
            }
            if let (Some(k), Some(support)) = (limit, side.cost_support.as_mut()) {
                support.maximum_request_lots = k;
                support.covered.truncate(cells);
                support.covered.shrink_to_fit();
                support.partial.truncate(cells);
                support.partial[k] = None;
                support.partial.shrink_to_fit();
            } else {
                side.cost_support = None;
            }
        }
    }

    // Integrate exp(κ(u-t₀)) and (t₀-u) exp(κ(u-t₀)) exactly in time.
    // Splitting a constant profile with unrelated WAL events must not
    // change either mass or its rate derivative.
    fn sojourn(&self, now: u64, dt: f64) -> (f64, f64) {
        let end = self.offset(now);
        let x = self.rate * dt;
        let duration = if x == 0.0 { dt } else { -(-x).exp_m1() / self.rate };
        let lag = if x < f64::EPSILON.sqrt().sqrt() {
            dt * (0.5 - x / 12.0 + x * x * x / 720.0)
        } else {
            1.0 / self.rate - dt / x.exp_m1()
        };
        let weight = duration * (self.rate * end).exp();
        (weight, (lag - end) * weight)
    }

    pub(super) fn interrupt(&mut self) {
        self.standing = None;
        for (side, count) in self.sides.iter_mut().zip(&mut self.censored.unscored) {
            if side.forecast.take().is_some() { *count = count.saturating_add(1); }
        }
    }

    /// Credit and score the previous sojourn before taking the current
    /// profile and freezing its prospective forecast.
    pub(super) fn observe(&mut self, before: &State, after: &State) {
        let now = after.clock_ns;
        let units = after.config.contract.units();
        let Some(needed) = self.needed else { return };
        let basis = (units.tick, units.lot);
        if self.basis != Some(basis) || now < self.scale_ns {
            *self = Self { basis: Some(basis), needed: Some(needed), scale_ns: now, ..Self::default() };
        }
        let budget = after.calibration_index_budget_bytes() as usize;
        let capacity = Self::capacity(budget);
        if capacity.is_none_or(|limit| limit < needed) {
            self.censored.budget_limited_records = self.censored.budget_limited_records.saturating_add(1);
        }
        if capacity.is_none_or(|k| k < self.tracked) { self.trim(budget); }
        let Some(limit) = capacity else {
            return;
        };
        // Geometric growth avoids restarting a cohort on every one-lot
        // increase. A size above the admitted prefix remains Unknown.
        if self.tracked < needed && self.tracked < limit {
            self.tracked = needed.max(self.tracked.saturating_mul(2)).min(limit);
        }
        let tracked = self.tracked;
        if self.rate * self.offset(now) > MAXIMUM_SCALE_EXPONENT {
            self.fold(now);
        }
        if let Some(mut standing) = self.standing.take() {
            if now > standing.since_ns {
                let dt = (now - standing.since_ns) as f64 / 1e9;
                let (weight, age) = self.sojourn(now, dt);
                for (index, (side, profile)) in self.sides.iter_mut().zip(&mut standing.profiles).enumerate() {
                    if profile.is_none() { continue; }
                    let widening = !side.seconds.is_empty() && side.seconds.len() != standing.tracked + 1;
                    if !side.admit_width(standing.tracked) {
                        self.censored.allocation_refusals = self.censored.allocation_refusals.saturating_add(1);
                        *profile = None;
                        continue;
                    }
                    if widening {
                        let count = &mut self.censored.width_changes[index];
                        *count = count.saturating_add(1);
                    }
                    if let Some(prefix) = profile {
                        if standing.credited {
                            side.credit_time(prefix.len(), weight, age);
                        } else {
                            side.credit(prefix, standing.tracked, weight, age);
                        }
                    }
                }
                standing.credited = true;
            }
            // Forecasts whose target this sojourn reached: the D standing at T.
            for index in 0..2 {
                let due = self.sides[index].forecast.as_ref()
                    .is_some_and(|forecast| forecast.target_ns <= now && forecast.target_ns >= standing.since_ns);
                let stale = self.sides[index].forecast.as_ref()
                    .is_some_and(|forecast| forecast.target_ns < standing.since_ns);
                if stale {
                    // The book was not observed at T (a gap or restart).
                    self.sides[index].forecast = None;
                    self.censored.unscored[index] = self.censored.unscored[index].saturating_add(1);
                }
                if !due {
                    continue;
                }
                let Some(forecast) = self.sides[index].forecast.take() else { continue };
                let Some(realized) = standing.profiles[index].as_ref().map(Vec::len) else {
                    self.censored.unscored[index] = self.censored.unscored[index].saturating_add(1);
                    continue;
                };
                self.score_forecast(index, &forecast, realized, now);
            }
            self.standing = Some(standing);
        }
        let coverage = after.book.coverage.as_ref().filter(|_| after.book.invalid.is_none())
            .map(|range| (range.bid_floor, range.ask_ceiling));
        let book = (after.book.epoch, after.book.sequence, coverage);
        let (Ok(own), Ok(certain)) = (after.own_displayed_bounds(), after.own_displayed_certain()) else {
            self.interrupt();
            return;
        };
        let previous = (before.book.epoch, before.book.sequence, before.book.coverage.as_ref()
            .filter(|_| before.book.invalid.is_none()).map(|range| (range.bid_floor, range.ask_ceiling)));
        if let Some(standing) = self.standing.as_mut()
            && standing.tracked == tracked && &standing.own == own && &standing.certain == certain
            && (standing.book == book || (standing.book == previous && previous.0 == book.0
                && previous.2 == book.2 && standing.profiles.iter().all(Option::is_some)
                && Self::same_prefix(before, after, own, tracked)))
        {
            if standing.book != book {
                self.censored.unchanged_prefix_updates = self.censored.unchanged_prefix_updates.saturating_add(1);
            }
            standing.book = book;
            standing.since_ns = now;
        } else {
            let buffers = self.standing.take().map_or([None, None], |s| s.profiles);
            let Ok((profiles, ambiguous)) = Self::profiles(after, own, tracked, buffers) else {
                self.censored.allocation_refusals = self.censored.allocation_refusals.saturating_add(1);
                self.interrupt();
                return;
            };
            for (count, censored) in self.censored.ambiguous.iter_mut().zip(ambiguous) {
                *count = count.saturating_add(u64::from(censored));
            }
            self.standing = Some(Standing { since_ns: now, book, credited: false, own: own.clone(), certain: certain.clone(), tracked, profiles });
        }
        // Freeze forecasts for sides with none outstanding.
        if let Some(target) = after.control.as_ref().map(|control| control.continuation.operating_end_ns)
            .filter(|target| *target > now)
        {
            for index in 0..2 {
                if self.sides[index].forecast.is_some() {
                    continue;
                }
                let standing_lots = self.standing.as_ref().and_then(|standing| standing.profiles[index].as_ref()).map(Vec::len);
                let Some(standing_lots) = standing_lots else { continue };
                let Some((probability, derivative)) = Self::law(&self.sides[index]) else { continue };
                self.sides[index].forecast = Some(DepthForecast { target_ns: target, probability, derivative, standing_lots });
            }
        }
    }

    /// Score one matured forecast and take the Newton step on κ.
    fn score_forecast(&mut self, index: usize, forecast: &DepthForecast, realized: usize, now: u64) {
        // A forecast frozen under a smaller K scores a deeper D against its
        // last cell, D ≥ that K.
        let last = forecast.probability.len().saturating_sub(1);
        let realized = realized.min(last);
        let score = &mut self.sides[index].score;
        score.scored = score.scored.saturating_add(1);
        if realized == forecast.standing_lots.min(last) {
            score.persisted = score.persisted.saturating_add(1);
        }
        let Some(&probability) = forecast.probability.get(realized) else { return };
        score.probability += probability;
        if !(probability > 0.0) {
            score.impossible = score.impossible.saturating_add(1);
            return;
        }
        score.log_score += probability.ln();
        let gradient = forecast.derivative[realized] / probability;
        let curvature: f64 = forecast.probability.iter().zip(&forecast.derivative)
            .filter(|(p, _)| **p > 0.0).map(|(p, q)| (q / p.sqrt()).powi(2)).sum();
        let elapsed = self.last_scored_ns.map_or(0.0, |last| now.saturating_sub(last) as f64 / 1e9);
        let information = (-self.rate * elapsed).exp() * self.rate_information + curvature;
        if !information.is_finite() || !gradient.is_finite() { return; }
        self.rate_information = information;
        self.last_scored_ns = Some(now);
        // The common decay cancels. Do not rebuild both probability
        // and derivative vectors just to recover the first age moment.
        let total = self.sides.iter().flat_map(|side| &side.seconds).sum::<f64>();
        if !(total > 0.0 && total.is_finite()) { return; }
        let age = self.offset(now) + self.sides.iter().flat_map(|side| &side.age).sum::<f64>() / total;
        if !(self.rate_information > 0.0 && age > 0.0 && age.is_finite()) {
            return;
        }
        let step = (gradient / self.rate_information).clamp(-1.0 / age, 1.0 / age);
        let rate = (self.rate + step).max(0.0);
        if rate != self.rate && rate.is_finite() {
            self.fold(now);
            self.rate = rate;
        }
    }

    // The prior standing profile is valid on both sides and own bounds
    // and coverage have not changed. Match native levels up to the last
    // consumed atom (at least the external touch even for K=0). A deep
    // delta above that rank cannot affect either midpoint or prefix cost.
    fn same_prefix(
        before: &State, after: &State, own: &std::collections::BTreeMap<(i64, i64), i128>, tracked: usize,
    ) -> bool {
        let Some(range) = after.book.coverage.as_ref() else { return false };
        let atoms = (tracked as i128 * i128::from(after.config.contract.units().lot)).max(1);
        let matches = |owner: i64, a: &mut dyn Iterator<Item = (&i64, &i64)>,
            b: &mut dyn Iterator<Item = (&i64, &i64)>| {
            let mut left = atoms;
            loop {
                let (price, old, new) = match (a.next(), b.next()) {
                    (None, None) => return true,
                    (Some((&p, &x)), Some((&q, &y))) if p == q => (p, x, y),
                    _ => return false,
                };
                let held = own.get(&(owner, price)).copied().unwrap_or(0);
                let used = |size: i64| (i128::from(size) - held).clamp(0, left);
                let consumed = used(old);
                if consumed != used(new) { return false; }
                left -= consumed;
                if left == 0 { return true; }
            }
        };
        matches(1, &mut before.book.bids.iter().rev().take_while(|(p, _)| **p >= range.bid_floor),
            &mut after.book.bids.iter().rev().take_while(|(p, _)| **p >= range.bid_floor))
            && matches(-1, &mut before.book.asks.iter().take_while(|(p, _)| **p <= range.ask_ceiling),
                &mut after.book.asks.iter().take_while(|(p, _)| **p <= range.ask_ceiling))
    }

    /// Distances of the displayed lots from the external mid, ticks, as
    /// prefix sums, for [sell into the bids, buy from the asks]. None for
    /// both while the book is invalid, uncovered or one-sided, or while a
    /// level setting the mid is ambiguous between own and external quantity
    /// (`State::own_display_ambiguous`); None for a side whose profile walks
    /// through an ambiguous level (its external depth is not known).
    fn profiles(
        state: &State, own: &std::collections::BTreeMap<(i64, i64), i128>, tracked: usize,
        mut buffers: [Option<Vec<Interval>>; 2],
    ) -> mm_core::Result<([Option<Vec<Interval>>; 2], [bool; 2])> {
        let book = &state.book;
        let units = state.config.contract.units();
        let (Some(coverage), None) = (book.coverage.as_ref(), book.invalid.as_ref()) else { return Ok(([None, None], [false; 2])) };
        if units.tick <= 0 || units.lot <= 0 {
            return Ok(([None, None], [false; 2]));
        }
        let external = |owner: i64, price: i64, quantity: i64| {
            (i128::from(quantity) - own.get(&(owner, price)).copied().unwrap_or(0)).max(0)
        };
        let bids = || book.bids.iter().rev().take_while(|(price, _)| **price >= coverage.bid_floor)
            .map(|(&price, &quantity)| (price, external(1, price, quantity))).filter(|(_, quantity)| *quantity > 0);
        let asks = || book.asks.iter().take_while(|(price, _)| **price <= coverage.ask_ceiling)
            .map(|(&price, &quantity)| (price, external(-1, price, quantity))).filter(|(_, quantity)| *quantity > 0);
        let ambiguous = |owner: i64, price: i64| state.own_display_ambiguous(owner, price).unwrap_or(true);
        // The mid's levels: from the best to the first with external depth.
        let unclear = |owner: i64, levels: &mut dyn Iterator<Item = (&i64, &i64)>, beyond: &dyn Fn(i64) -> bool| {
            for (&price, &quantity) in levels {
                if beyond(price) {
                    return false;
                }
                if ambiguous(owner, price) {
                    return true;
                }
                if external(owner, price, quantity) > 0 {
                    return false;
                }
            }
            false
        };
        if unclear(1, &mut book.bids.iter().rev(), &|price| price < coverage.bid_floor)
            || unclear(-1, &mut book.asks.iter(), &|price| price > coverage.ask_ceiling)
        {
            return Ok(([None, None], [true; 2]));
        }
        let (Some((bid, _)), Some((ask, _))) = (bids().next(), asks().next()) else { return Ok(([None, None], [false; 2])) };
        let twice_mid = i128::from(bid) + i128::from(ask);
        let lot = i128::from(units.lot);
        let Some(scale) = lot.checked_mul(i128::from(units.tick) * 2) else {
            return Ok(([None, None], [false; 2]));
        };
        // Sum exact native price × quantity numerators, then divide once
        // with outward rounding. This also covers partial levels in a lot.
        let mut memory_refused = false;
        let mut side = |owner: i64, levels: &mut dyn Iterator<Item = (&i64, &i64)>| -> Option<Vec<Interval>> {
            let mut prefix = buffers[usize::from(owner < 0)].take().unwrap_or_default();
            prefix.clear();
            if prefix.try_reserve_exact(tracked).is_err() {
                memory_refused = true;
                return None;
            }
            let mut total = 0_i128;
            let mut need = lot;
            for (&price, &displayed) in levels {
                if ambiguous(owner, price) {
                    return None;
                }
                let distance = (i128::from(price) * 2 - twice_mid) * -i128::from(owner);
                if distance < 0 {
                    return None;
                }
                let mut quantity = external(owner, price, displayed);
                while quantity > 0 && prefix.len() < tracked {
                    let take = quantity.min(need);
                    total = total.checked_add(distance.checked_mul(take)?)?;
                    quantity -= take;
                    need -= take;
                    if need == 0 {
                        prefix.push(Interval::from_integer(total)
                            .div_positive(Interval::from_integer(scale)).ok()?.max(Interval::point(0.0)));
                        need = lot;
                    }
                }
                if prefix.len() >= tracked {
                    break;
                }
            }
            Some(prefix)
        };
        let profiles = [
            side(1, &mut book.bids.iter().rev().take_while(|(price, _)| **price >= coverage.bid_floor)),
            side(-1, &mut book.asks.iter().take_while(|(price, _)| **price <= coverage.ask_ceiling)),
        ];
        if memory_refused { return Err("disposal profile allocation refused".into()); }
        // Arithmetic failures are also unusable observations.
        let ambiguous = [profiles[0].is_none(), profiles[1].is_none()];
        Ok((profiles, ambiguous))
    }
}

#[test]
fn time_on_the_same_depth_does_not_refute_the_disposal_law() {
    // Cells d = 0..=2 lots, on the sell side only.
    let observed = |seconds: [f64; 3]| ExitDepthLaw {
        basis: Some((1, 1)), tracked: 2, needed: Some(2),
        sides: [DepthSide {
            seconds: seconds.to_vec(), age: vec![0.; 3],
            cost_support: Some(SweepCostSupport {
                covered: vec![None; 3], partial: vec![None; 3], maximum_request_lots: 2,
            }),
            ..DepthSide::default()
        }, DepthSide::default()],
        ..ExitDepthLaw::default()
    };
    // Mean 1.75 of 2 lots: two sweeps.
    let law = observed([0., 1., 3.]).published();
    assert!(law.is_some());
    assert!(!observed([0., 1., 4.]).refutes(law.as_ref(), Some(2)));
    // Mean 0.8 of 2 lots: three sweeps.
    assert!(observed([4., 4., 2.]).refutes(law.as_ref(), Some(2)));
    assert!(observed([0., 1., 3.]).refutes(None, Some(2)));
}

#[test]
fn the_disposal_law_is_tested_at_the_lots_funded_now() {
    // `needed` is 4 lots from an earlier cut; 3 lots are funded now.
    let observed = |seconds: [f64; 5]| ExitDepthLaw {
        basis: Some((1, 1)), tracked: 4, needed: Some(4),
        sides: [DepthSide {
            seconds: seconds.to_vec(), age: vec![0.; 5],
            cost_support: Some(SweepCostSupport {
                covered: vec![None; 5], partial: vec![None; 5], maximum_request_lots: 4,
            }),
            ..DepthSide::default()
        }, DepthSide::default()],
        ..ExitDepthLaw::default()
    };
    // Always 3 lots displayed: one sweep for 3 lots, two for 4.
    let law = observed([0., 0., 0., 1., 0.]).published();
    // 2 or 4 lots, equally long: two sweeps for either.
    let spread = observed([0., 0., 1., 0., 1.]);
    assert!(!spread.refutes(law.as_ref(), Some(4)));
    assert!(spread.refutes(law.as_ref(), Some(3)));
    // Without a funded domain no sweep is planned.
    assert!(!spread.refutes(law.as_ref(), None));
}
