//! Prospective diagnostics of external displayed depth.
use super::*;

/// Time-weighted public law of the displayed depth an authorized reduction
/// sweeps (#407 K4/K6 terminal disposal, final design §1 "退出价由可成交盘口、
/// 费用、深度覆盖和执行不确定性给出", §7 point law from a normalized model,
/// §12/§16.2 forgetting from the prospective error).
///
/// Observed on every committed record from the public book less own
/// displayed quantity (what a reduction can take): for each reducing side,
/// the whole lots D displayed inside the covered book (counted up to the
/// tracked maximum K, the last cell holding D ≥ K) and the distance from
/// the mid of each lot j ≤ D, ticks (lot j's own average price over the
/// atoms it spans). Each standing profile is credited for the time it
/// stood, discounted by exp(−κ·age):
///   P(D = d)                   = m_d / Σ m,
///   E[Σ_{j≤m} dist_j ; D ≥ m]  = covered[m] / Σ m,
///   E[Σ_{j≤d} dist_j ; D = d]  = partial[d] / Σ m,
/// m_d the discounted seconds with D = d. Costs are stored as sums over d:
/// a profile with D = d adds its prefix sums to covered[1..=d]
/// and its last one to partial[d]. K is the largest |q| any funded
/// continuation has needed (`require`): only those inventories are ever
/// disposed; deeper depth is one cell. Memory per side: (K + 1) f64 for each
/// of the masses, ages, partial sums and the three covered sums (`DepthSide`);
/// the profile of one record holds at most K prefix sums per side, and one
/// credit costs O(D). `changes` counts discounted changes of the profile.
///
/// Storage. Every sum is kept relative to the reference time t₀
/// (`scale_ns`): the discounted value is stored × exp(−κ(t − t₀)), and a
/// credit at time u (the midpoint of the sojourn it credits) is stored with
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
    revision: u64,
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
    /// Mass recorded as D ≥ `level` before K grew past `level`: it cannot
    /// be split over the deeper cells it was merged from. The effective law
    /// (`effective`) spreads it over d ≥ level in the shape of the cells
    /// observed there since (declared: the same stationary law). Without any
    /// such observation the side's law is valid only up to `level` lots.
    truncated: Option<Truncated>,
    /// covered[m] over the profiles with D = d < K, split by whether d is
    /// below the truncated level (exact) or at or above it (scaled with the
    /// spread mass, `EffectiveSide::cost_scale`), and over the last cell
    /// D ≥ K (kept apart: when K grows, that cell's mass and costs leave for
    /// the truncated mass, `grow`). Index m = 0..=K, cell 0 empty.
    covered_exact: Vec<f64>,
    covered_spread: Vec<f64>,
    covered_last: Vec<f64>,
    /// partial[d], d = 0..=K: the last prefix sum of the profiles with
    /// D = d < K.
    partial: Vec<f64>,
    changes: f64,
    forecast: Option<DepthForecast>,
    score: DepthScore,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Truncated {
    level: usize,
    seconds: f64,
    age: f64,
}

/// One side's law with the truncated mass spread (`DepthSide::truncated`):
/// stored seconds and ages per cell, the factor each cost row d is scaled
/// by, and the largest number of lots it describes.
struct EffectiveSide {
    seconds: Vec<f64>,
    age: Vec<f64>,
    cost_scale: Vec<f64>,
}

impl DepthSide {
    /// Join mass known only as D ≥ `level` to the truncated mass, at the
    /// lowest level it has.
    fn truncate(&mut self, level: usize, seconds: f64, age: f64) {
        if seconds > 0.0 || age != 0.0 {
            let truncated = self.truncated.get_or_insert(Truncated { level, seconds: 0.0, age: 0.0 });
            truncated.level = truncated.level.min(level);
            truncated.seconds += seconds;
            truncated.age += age;
        }
    }

    /// Credit one standing profile (its prefix sums, counted up to
    /// `counted_to` lots) with `weight` stored seconds and `age`.
    fn credit(&mut self, prefix: &[f64], counted_to: usize, weight: f64, age: f64) {
        let tracked = self.seconds.len() - 1;
        let d = prefix.len();
        if d == counted_to && d < tracked {
            // Counted up to a smaller K that has grown since: the profile
            // says only D ≥ that K.
            self.truncate(d, weight, age);
            return;
        }
        self.seconds[d] += weight;
        self.age[d] += age;
        let covered = if d == tracked {
            &mut self.covered_last
        } else {
            if let Some(&last) = prefix.last() {
                self.partial[d] += weight * last;
            }
            if self.truncated.as_ref().is_some_and(|truncated| d >= truncated.level) {
                &mut self.covered_spread
            } else {
                &mut self.covered_exact
            }
        };
        for (sum, value) in covered[1..].iter_mut().zip(prefix) {
            *sum += weight * value;
        }
    }

    /// E[Σ_{j≤m} dist; D ≥ m] for m = 0..=K and E[Σ_{j≤d} dist; D = d]
    /// for d = 0..=K of the effective law, ticks, with its total stored mass.
    /// Every cell at or above the truncated level, the last included,
    /// carries the same spread scale.
    fn costs(&self, effective: &EffectiveSide, total: f64) -> (Vec<f64>, Vec<f64>) {
        let spread = effective.cost_scale[self.seconds.len() - 1];
        let covered = self.covered_exact.iter().zip(&self.covered_spread).zip(&self.covered_last)
            .map(|((exact, below_last), last)| (exact + spread * (below_last + last)) / total).collect();
        let partial = self.partial.iter().zip(&effective.cost_scale)
            .map(|(partial, scale)| partial * scale / total).collect();
        (covered, partial)
    }

    fn effective(&self) -> EffectiveSide {
        let tracked = self.seconds.len().saturating_sub(1);
        let mut effective = EffectiveSide {
            seconds: self.seconds.clone(), age: self.age.clone(),
            cost_scale: vec![1.0; self.seconds.len()],
        };
        if let Some(truncated) = &self.truncated {
            let level = truncated.level.min(tracked);
            let deeper: f64 = self.seconds[level..].iter().sum();
            if deeper > 0.0 {
                let scale = truncated.seconds / deeper;
                for d in level..=tracked {
                    effective.age[d] += truncated.age * self.seconds[d] / deeper;
                    effective.seconds[d] += scale * self.seconds[d];
                    effective.cost_scale[d] = 1.0 + scale;
                }
            } else {
                effective.seconds[level] += truncated.seconds;
                effective.age[level] += truncated.age;
            }
        }
        effective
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
}

#[derive(Clone)]
struct Standing {
    since_ns: u64,
    book: (u64, u64),
    own: std::collections::BTreeMap<(i64, i64), i128>,
    /// The own quantity certainly displayed (the lower bound): where it
    /// differs from `own` a level is ambiguous.
    certain: std::collections::BTreeMap<(i64, i64), i128>,
    /// K the profiles were counted up to.
    tracked: usize,
    /// Per side: prefix sums Σ_{j≤m} dist_j, m = 1..=D; None while the side
    /// is not covered.
    profiles: [Option<Vec<f64>>; 2],
}

/// Largest exponent κ(t − t₀) kept before folding (binary64 range).
const MAXIMUM_SCALE_EXPONENT: f64 = 600.0;

impl ExitDepthLaw {
    /// Seconds from t₀ to `ns`.
    fn offset(&self, ns: u64) -> f64 {
        (ns as f64 - self.scale_ns as f64) / 1e9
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
            for cell in side.covered_exact.iter_mut().chain(&mut side.covered_spread)
                .chain(&mut side.covered_last).chain(&mut side.partial)
            {
                *cell *= factor;
            }
            if let Some(truncated) = &mut side.truncated {
                truncated.age = factor * (truncated.age + delta * truncated.seconds);
                truncated.seconds *= factor;
            }
            side.changes *= factor;
        }
        self.scale_ns = now;
    }

    /// p_d and ∂p_d/∂κ of one side at `now`, with the side's discounted
    /// mass. None without mass.
    fn law(&self, side: &DepthSide, now: u64) -> Option<(Vec<f64>, Vec<f64>, f64, f64)> {
        let side = side.effective();
        let delta = self.offset(now);
        let factor = (-self.rate * delta).exp();
        let total: f64 = side.seconds.iter().sum::<f64>() * factor;
        if !(total > 0.0 && total.is_finite()) {
            return None;
        }
        let sensitivity: Vec<f64> = side.seconds.iter().zip(&side.age)
            .map(|(mass, age)| -factor * (delta * mass + age)).collect();
        let total_sensitivity: f64 = sensitivity.iter().sum();
        let probability: Vec<f64> = side.seconds.iter().map(|mass| mass * factor / total).collect();
        let derivative = probability.iter().zip(&sensitivity)
            .map(|(p, q)| (q - p * total_sensitivity) / total).collect();
        // Mass-weighted mean age of the side's retained seconds.
        let age = -total_sensitivity / total;
        Some((probability, derivative, total, age))
    }

    /// The law as the Core reads it (`DisposalDepthLaw`): each covered
    /// side's P(D = d) and sweep costs over the stored mass (the common
    /// discount factor cancels in every ratio).
    pub(super) fn published(&self) -> Option<mm_core::control::model::DisposalDepthLaw> {
        let (tick_atoms, lot_atoms) = self.basis?;
        let sides = std::array::from_fn(|index| {
            let side = &self.sides[index];
            let effective = side.effective();
            let total: f64 = effective.seconds.iter().sum();
            if !(total > 0.0 && total.is_finite()) {
                return None;
            }
            let (covered, partial) = side.costs(&effective, total);
            Some(mm_core::control::model::DisposalDepthSide {
                probability: effective.seconds.iter().map(|mass| mass / total).collect(),
                covered,
                partial,
            })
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
        self.censored
    }

    pub(super) fn rate(&self) -> f64 {
        self.rate
    }

    pub(super) fn revision(&self) -> u64 { self.revision }

    /// Track at least `lots`: the largest |q| of the funded continuation
    /// a solve needed. K never shrinks (a smaller domain reads the cells it
    /// needs); growing past it keeps everything learned (`grow`).
    pub(super) fn require(&mut self, lots: usize) {
        self.needed = Some(self.needed.map_or(lots, |needed| needed.max(lots)));
    }

    /// Extend K to `tracked`. The cells d < K and their costs are exact and
    /// stay; the old D ≥ K cell joins the side's truncated mass (at the
    /// lowest level it has) and its costs, which stop at K lots, are
    /// dropped; κ, its information, the scores and the outstanding forecasts
    /// are independent of K and stay.
    fn grow(&mut self, tracked: usize) {
        let old = self.tracked;
        for side in &mut self.sides {
            let (seconds, age) = (side.seconds[old], side.age[old]);
            side.seconds[old] = 0.0;
            side.age[old] = 0.0;
            side.covered_last.iter_mut().for_each(|cell| *cell = 0.0);
            side.truncate(old, seconds, age);
            for cells in [&mut side.seconds, &mut side.age, &mut side.covered_exact, &mut side.covered_spread,
                &mut side.covered_last, &mut side.partial]
            {
                cells.resize(tracked + 1, 0.0);
            }
        }
        self.tracked = tracked;
    }

    /// Credit the profile that stood until this record, score a forecast
    /// whose target it reached, freeze a new one, then take the profile the
    /// record leaves standing.
    pub(super) fn observe(&mut self, after: &State) {
        let now = after.clock_ns;
        let units = after.config.contract.units();
        let Some(tracked) = self.needed else { return };
        let basis = (units.tick, units.lot);
        if self.basis != Some(basis) {
            let revision = self.revision.saturating_add(1);
            *self = Self { basis: Some(basis), tracked, needed: Some(tracked), scale_ns: now, revision, ..Self::default() };
            for side in &mut self.sides {
                for cells in [&mut side.seconds, &mut side.age, &mut side.covered_exact, &mut side.covered_spread,
                    &mut side.covered_last, &mut side.partial]
                {
                    *cells = vec![0.0; tracked + 1];
                }
            }
        } else if tracked > self.tracked {
            self.grow(tracked);
            self.revision = self.revision.saturating_add(1);
        }
        let tracked = self.tracked;
        if self.rate * self.offset(now) > MAXIMUM_SCALE_EXPONENT {
            self.fold(now);
        }
        if let Some(standing) = self.standing.take() {
            if now > standing.since_ns {
                let dt = (now - standing.since_ns) as f64 / 1e9;
                // The sojourn credited at its midpoint u.
                let middle = self.offset(standing.since_ns) + 0.5 * dt;
                let weight = dt * (self.rate * middle).exp();
                if standing.profiles.iter().any(Option::is_some) {
                    self.revision = self.revision.saturating_add(1);
                }
                for (side, profile) in self.sides.iter_mut().zip(&standing.profiles) {
                    if let Some(prefix) = profile {
                        side.credit(prefix, standing.tracked, weight, -middle * weight);
                    }
                }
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
        // Freeze forecasts for sides with none outstanding.
        if let Some(target) = after.control.as_ref().map(|control| control.continuation.operating_end_ns)
            .filter(|target| *target > now)
        {
            for index in 0..2 {
                if self.sides[index].forecast.is_some() {
                    continue;
                }
                let standing_lots = self.standing.as_ref().and_then(|standing| standing.profiles[index].as_ref()).map(Vec::len);
                let (Some(standing_lots), Some((probability, derivative, _, _))) =
                    (standing_lots, self.law(&self.sides[index], now)) else { continue };
                self.sides[index].forecast = Some(DepthForecast { target_ns: target, probability, derivative, standing_lots });
            }
        }
        let book = (after.book.epoch, after.book.sequence);
        let (Ok(own), Ok(certain)) = (after.own_displayed_bounds(), after.own_displayed_certain()) else {
            self.standing = None;
            return;
        };
        if let Some(standing) = self.standing.as_mut()
            && standing.book == book && &standing.own == own && &standing.certain == certain
        {
            standing.since_ns = now;
            return;
        }
        let (profiles, ambiguous) = Self::profiles(after, own, tracked);
        for (count, censored) in self.censored.ambiguous.iter_mut().zip(ambiguous) {
            *count = count.saturating_add(u64::from(censored));
        }
        if let Some(standing) = &self.standing {
            let at = self.offset(now);
            let weight = (self.rate * at).exp();
            for ((side, old), new) in self.sides.iter_mut().zip(&standing.profiles).zip(&profiles) {
                if old.is_some() && new.is_some() && old != new {
                    side.changes += weight;
                }
            }
        }
        self.standing = Some(Standing { since_ns: now, book, own: own.clone(), certain: certain.clone(), tracked, profiles });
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
            .filter(|(p, _)| **p > 0.0).map(|(p, q)| q * q / p).sum();
        let elapsed = self.last_scored_ns.map_or(0.0, |last| now.saturating_sub(last) as f64 / 1e9);
        self.rate_information = (-self.rate * elapsed).exp() * self.rate_information + curvature;
        self.last_scored_ns = Some(now);
        // Mean age of the retained mass over both sides.
        let ages: Vec<(f64, f64)> = self.sides.iter().filter_map(|side| self.law(side, now))
            .map(|(_, _, total, age)| (total, age)).collect();
        let total: f64 = ages.iter().map(|(total, _)| total).sum();
        let age = ages.iter().map(|(total, age)| total * age).sum::<f64>() / total;
        if !(self.rate_information > 0.0 && age > 0.0 && gradient.is_finite()) {
            return;
        }
        let step = (gradient / self.rate_information).clamp(-1.0 / age, 1.0 / age);
        let rate = (self.rate + step).max(0.0);
        if rate != self.rate && rate.is_finite() {
            self.fold(now);
            self.rate = rate;
            self.revision = self.revision.saturating_add(1);
        }
    }

    /// Distances of the displayed lots from the external mid, ticks, as
    /// prefix sums, for [sell into the bids, buy from the asks]. None for
    /// both while the book is invalid, uncovered or one-sided, or while a
    /// level setting the mid is ambiguous between own and external quantity
    /// (`State::own_display_ambiguous`); None for a side whose profile walks
    /// through an ambiguous level (its external depth is not known).
    pub(super) fn profiles(
        state: &State, own: &std::collections::BTreeMap<(i64, i64), i128>, tracked: usize,
    ) -> ([Option<Vec<f64>>; 2], [bool; 2]) {
        let book = &state.book;
        let units = state.config.contract.units();
        let (Some(coverage), None) = (book.coverage.as_ref(), book.invalid.as_ref()) else { return ([None, None], [false; 2]) };
        if units.tick <= 0 || units.lot <= 0 {
            return ([None, None], [false; 2]);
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
            return ([None, None], [true; 2]);
        }
        let (Some((bid, _)), Some((ask, _))) = (bids().next(), asks().next()) else { return ([None, None], [false; 2]) };
        let mid = (bid as f64 + ask as f64) / 2.0;
        let lot = i128::from(units.lot);
        let tick = units.tick as f64;
        // Every covered level is read (an ambiguous one may hold external
        // lots even where the own upper bound covers its quantity).
        let side = |owner: i64, levels: &mut dyn Iterator<Item = (&i64, &i64)>, sign: f64| -> Option<Vec<f64>> {
            let mut prefix = Vec::new();
            let mut total = 0.0;
            // Atoms still needed to complete the current lot, and its product.
            let mut need = lot;
            let mut product = 0.0;
            for (&price, &displayed) in levels {
                if ambiguous(owner, price) {
                    return None;
                }
                let mut quantity = external(owner, price, displayed);
                while quantity > 0 && prefix.len() < tracked {
                    let take = quantity.min(need);
                    product += price as f64 * take as f64;
                    quantity -= take;
                    need -= take;
                    if need == 0 {
                        total += sign * (product / lot as f64 - mid) / tick;
                        prefix.push(total);
                        need = lot;
                        product = 0.0;
                    }
                }
                if prefix.len() >= tracked {
                    break;
                }
            }
            Some(prefix)
        };
        let profiles = [
            side(1, &mut book.bids.iter().rev().take_while(|(price, _)| **price >= coverage.bid_floor), -1.0),
            side(-1, &mut book.asks.iter().take_while(|(price, _)| **price <= coverage.ask_ceiling), 1.0),
        ];
        // A side's profile is None here only for an ambiguous level.
        let ambiguous = [profiles[0].is_none(), profiles[1].is_none()];
        (profiles, ambiguous)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The covered and partial sums give the costs of the per-(d, m) table
    /// they replace, through a growth of K with a truncated cell and a
    /// profile counted up to the old K, in O(K) memory per side.
    #[test]
    fn depth_costs_equal_the_per_depth_table_through_growth() {
        let mut law = ExitDepthLaw { basis: Some((1, 1)), tracked: 4, needed: Some(4), ..ExitDepthLaw::default() };
        for side in &mut law.sides {
            for cells in [&mut side.seconds, &mut side.age, &mut side.covered_exact, &mut side.covered_spread,
                &mut side.covered_last, &mut side.partial]
            {
                *cells = vec![0.0; 5];
            }
        }
        // The table the sums replace: (d, weight, prefix) of every credit
        // with D = d exactly, and the K the cells were counted to.
        let mut table: Vec<(usize, f64, Vec<f64>)> = Vec::new();
        let profile = |d: usize, seed: f64| (1..=d).map(|j| seed * j as f64 + 0.25 * (j * j) as f64).collect::<Vec<_>>();
        let credits = [(0, 1.0), (2, 0.5), (4, 2.0), (1, 0.75), (3, 1.25), (4, 0.5), (2, 1.5)];
        for (index, &(d, weight)) in credits.iter().enumerate() {
            let prefix = profile(d, index as f64 + 1.0);
            law.sides[0].credit(&prefix, 4, weight, -weight);
            table.push((d, weight, prefix));
        }
        law.grow(7);
        // The D ≥ 4 cell left for the truncated mass with its costs.
        table.retain(|(d, _, _)| *d < 4);
        let truncated_seconds = 2.5;
        assert_eq!(law.sides[0].truncated.as_ref().map(|t| (t.level, t.seconds)), Some((4, truncated_seconds)));
        // A profile counted up to the old K = 4 joins the truncated mass.
        law.sides[0].credit(&profile(4, 9.0), 4, 0.5, -0.5);
        assert_eq!(law.sides[0].truncated.as_ref().map(|t| t.seconds), Some(truncated_seconds + 0.5));
        for (index, &(d, weight)) in [(5, 1.0), (7, 0.75), (2, 0.25), (6, 2.0), (4, 1.0)].iter().enumerate() {
            let prefix = profile(d, index as f64 + 10.0);
            law.sides[0].credit(&prefix, 7, weight, -weight);
            table.push((d, weight, prefix));
        }
        let side = &law.sides[0];
        let effective = side.effective();
        let total: f64 = effective.seconds.iter().sum();
        let (covered, partial) = side.costs(&effective, total);
        for m in 1..=7 {
            let expected: f64 = table.iter().filter(|(d, _, _)| *d >= m)
                .map(|(d, weight, prefix)| effective.cost_scale[*d] * weight * prefix[m - 1]).sum::<f64>() / total;
            assert!((covered[m] - expected).abs() <= 1e-12 * expected.abs().max(1.0), "covered {m}: {} {expected}", covered[m]);
        }
        for d in 1..7 {
            let expected: f64 = table.iter().filter(|(cell, _, _)| *cell == d)
                .map(|(_, weight, prefix)| effective.cost_scale[d] * weight * prefix[d - 1]).sum::<f64>() / total;
            assert!((partial[d] - expected).abs() <= 1e-12 * expected.abs().max(1.0), "partial {d}: {} {expected}", partial[d]);
        }
        // Six vectors of K + 1 cells per side, whatever depths occurred.
        for cells in [&side.seconds, &side.age, &side.covered_exact, &side.covered_spread, &side.covered_last, &side.partial] {
            assert_eq!(cells.len(), 8);
        }
    }

    /// The published law is the effective law normalized by its mass, with
    /// the same costs; a side never observed is absent, and a sweep's
    /// outcome law sums to one with the cost given f = min(lots, D).
    #[test]
    fn published_law_is_the_normalized_effective_law() {
        let mut law = ExitDepthLaw { basis: Some((1, 1)), tracked: 3, needed: Some(3), ..ExitDepthLaw::default() };
        for side in &mut law.sides {
            for cells in [&mut side.seconds, &mut side.age, &mut side.covered_exact, &mut side.covered_spread,
                &mut side.covered_last, &mut side.partial]
            {
                *cells = vec![0.0; 4];
            }
        }
        law.sides[0].credit(&[], 3, 1.0, 0.0);
        law.sides[0].credit(&[1.0], 3, 1.0, 0.0);
        law.sides[0].credit(&[0.5, 1.5, 3.0], 3, 2.0, 0.0);
        let published = law.published().unwrap();
        assert!(published.sides[1].is_none());
        let side = published.sides[0].as_ref().unwrap();
        assert_eq!(side.probability, vec![0.25, 0.25, 0.0, 0.5]);
        // covered[2] = E[Σ_{j≤2} dist; D ≥ 2] = 0.5 × 1.5; partial[1] = 0.25 × 1.
        assert_eq!((side.covered[2], side.partial[1]), (0.75, 0.25));
        let outcomes = published.sweep(0, 2).unwrap();
        assert_eq!(outcomes.iter().map(|o| (o.filled_lots, o.probability)).collect::<Vec<_>>(), vec![(0, 0.25), (1, 0.25), (2, 0.5)]);
        assert_eq!((outcomes[1].cost_ticks, outcomes[2].cost_ticks), (1.0, 1.5));
    }
}
