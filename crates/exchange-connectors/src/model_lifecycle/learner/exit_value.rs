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
////// Storage. Every sum is kept relative to the reference time t₀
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cost_support: Option<SweepCostSupport>,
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
/// stored seconds and ages per cell.
struct EffectiveSide {
    seconds: Vec<f64>,
    age: Vec<f64>,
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
        self.credit_time(d, counted_to, weight, age);
    }

    fn credit_time(&mut self, d: usize, counted_to: usize, weight: f64, age: f64) {
        let tracked = self.seconds.len() - 1;
        if d == counted_to && d < tracked {
            // Counted up to a smaller K that has grown since: the profile
            // says only D ≥ that K.
            self.truncate(d, weight, age);
            return;
        }
        self.seconds[d] += weight;
        self.age[d] += age;
    }

    fn effective(&self) -> EffectiveSide {
        let tracked = self.seconds.len().saturating_sub(1);
        let mut effective = EffectiveSide {
            seconds: self.seconds.clone(), age: self.age.clone(),
        };
        if let Some(truncated) = &self.truncated {
            let level = truncated.level.min(tracked);
            let deeper: f64 = self.seconds[level..].iter().sum();
            if deeper > 0.0 {
                let scale = truncated.seconds / deeper;
                for d in level..=tracked {
                    effective.age[d] += truncated.age * self.seconds[d] / deeper;
                    effective.seconds[d] += scale * self.seconds[d];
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
            Some(mm_core::control::model::DisposalDepthSide {
                probability: effective.seconds.iter().map(|mass| mass / total).collect(),
                cost_support: {
                    let mut support = side.cost_support.clone()?;
                    support.maximum_request_lots = side.truncated.as_ref().map_or(self.tracked, |tail| tail.level);
                    support
                },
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
            side.truncate(old, seconds, age);
            if let Some(support) = &mut side.cost_support {
                support.covered.resize(tracked + 1, None);
                support.partial.resize(tracked + 1, None);
            }
            for cells in [&mut side.seconds, &mut side.age]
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
        if self.basis != Some(basis) || self.sides.iter().any(|side| side.cost_support.is_none()) {
            let revision = self.revision.saturating_add(1);
            *self = Self { basis: Some(basis), tracked, needed: Some(tracked), scale_ns: now, revision, ..Self::default() };
            for side in &mut self.sides {
                side.cost_support = Some(SweepCostSupport {
                    covered: vec![None; tracked + 1],
                    partial: vec![None; tracked + 1],
                    maximum_request_lots: tracked,
                });
                for cells in [&mut side.seconds, &mut side.age]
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
        if let Some(mut standing) = self.standing.take() {
            if now > standing.since_ns {
                let dt = (now - standing.since_ns) as f64 / 1e9;
                // The sojourn credited at its midpoint u.
                let middle = self.offset(standing.since_ns) + 0.5 * dt;
                let weight = dt * (self.rate * middle).exp();
                // Every WAL cut still contributes its elapsed time. Only
                // the first credit of a physical observation schedules a
                // solve. Installing that solve is not new depth evidence.
                if !standing.credited && standing.profiles.iter().any(Option::is_some) {
                    self.revision = self.revision.saturating_add(1);
                }
                for (side, profile) in self.sides.iter_mut().zip(&standing.profiles) {
                    if let Some(prefix) = profile {
                        if standing.credited {
                            side.credit_time(prefix.len(), standing.tracked, weight, -middle * weight);
                        } else {
                            side.credit(prefix, standing.tracked, weight, -middle * weight);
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
        let coverage = after.book.coverage.as_ref().filter(|_| after.book.invalid.is_none())
            .map(|range| (range.bid_floor, range.ask_ceiling));
        let book = (after.book.epoch, after.book.sequence, coverage);
        let (Ok(own), Ok(certain)) = (after.own_displayed_bounds(), after.own_displayed_certain()) else {
            self.standing = None;
            return;
        };
        if let Some(standing) = self.standing.as_mut()
            && standing.tracked == tracked && standing.book == book && &standing.own == own && &standing.certain == certain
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
        self.standing = Some(Standing { since_ns: now, book, credited: false, own: own.clone(), certain: certain.clone(), tracked, profiles });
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
    ) -> ([Option<Vec<Interval>>; 2], [bool; 2]) {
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
        let twice_mid = i128::from(bid) + i128::from(ask);
        let lot = i128::from(units.lot);
        let Some(scale) = lot.checked_mul(i128::from(units.tick) * 2) else {
            return ([None, None], [false; 2]);
        };
        // Sum exact native price × quantity numerators, then divide once
        // with outward rounding. This also covers partial levels in a lot.
        let side = |owner: i64, levels: &mut dyn Iterator<Item = (&i64, &i64)>| -> Option<Vec<Interval>> {
            let mut prefix = Vec::new();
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
        // A side's profile is None here only for an ambiguous level.
        let ambiguous = [profiles[0].is_none(), profiles[1].is_none()];
        (profiles, ambiguous)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observed_depth() -> ExitDepthLaw {
        let mut law = ExitDepthLaw { basis: Some((1, 1)), tracked: 3, needed: Some(3), ..ExitDepthLaw::default() };
        for side in &mut law.sides {
            side.seconds = vec![0.0; 4];
            side.age = vec![0.0; 4];
            side.cost_support = Some(SweepCostSupport {
                covered: vec![None; 4],
                partial: vec![None; 4],
                maximum_request_lots: 3,
            });
        }
        law.sides[0].credit(&[], 3, 1.0, 0.0);
        law.sides[0].credit(&[Interval::point(1.0)], 3, 1.0, 0.0);
        law.sides[0].credit(&[0.5, 1.5, 3.0].map(Interval::point), 3, 1.0, 0.0);
        law.sides[0].credit(&[1.0, 3.5, 5.0].map(Interval::point), 3, 1.0, 0.0);
        law
    }

    #[test]
    fn sweep_preserves_cost_support_inside_one_fill_outcome() {
        let published = observed_depth().published().unwrap();
        let outcomes = published.sweep(0, 2).unwrap();
        assert_eq!(outcomes.iter().map(|o| (o.filled_lots, o.probability)).collect::<Vec<_>>(), vec![(0, 0.25), (1, 0.25), (2, 0.5)]);
        assert_eq!(outcomes[1].cost_ticks, Interval::point(1.0));
        assert_eq!(outcomes[2].cost_ticks, Interval::new(1.5, 3.5).unwrap());
    }

    #[test]
    fn expanding_depth_does_not_certify_previously_censored_costs() {
        let mut law = observed_depth();
        law.grow(4);
        law.sides[0].credit(&[1.0, 2.0, 3.0, 4.0].map(Interval::point), 4, 2.0, 0.0);
        let published = law.published().unwrap();
        assert_eq!(published.sweep(0, 2).unwrap()[2].cost_ticks, Interval::new(1.5, 3.5).unwrap());
        assert!(published.sweep(0, 4).is_err());
    }
}
