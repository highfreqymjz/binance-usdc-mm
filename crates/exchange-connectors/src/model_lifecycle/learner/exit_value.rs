//! Structural exit value for inventory carried at the local cut.
use super::*;
use mm_core::control::{
    reward::ValueVector,
    snapshot::HorizonFundingEvidence,
    terminal::{
        TerminalExitOutcome, TerminalExitRow, TerminalExitScope, TerminalExitValuation,
        TerminalRemainder,
    },
};

/// The exit value of every inventory in the funded lattice under the point
/// disposal law of `ExitDepthLaw` (#407 K4/K6): one branch per number of
/// lots the reduction at the operating end finds displayed, with its point
/// probability, and the remainder disposed by the same law afterwards.
pub(super) fn rows(
    state: &State,
    model: &Model,
    through: &Watermark,
    funding: &HorizonFundingEvidence,
    mark_variance_point: Option<f64>,
    price_response: Option<&mm_core::joint::response::PriceResponse>,
    depth: &ExitDepthLaw,
    excluded: Option<&ExcludedSettlement>,
) -> Result<(TerminalExitScope, Vec<TerminalExitRow>)> {
    let (lattice, _) = state.funded_continuation_domain(state.clock_ns, model.support.maximum_inventory_lots)?;
    let opening_mark = state.official_mark_support_money_per_lot(model)?;
    // α(s_T) per lot, money (design K4): the step rewards carry inventory in
    // the prediction coordinate M̃ = mid + Ψ(L; h) (`kernel::PointPrice`),
    // so the inventory that arrives at the operating end has been credited
    // α(s_T) = mid_T − M_T + Ψ(L; h_T) above its Official Mark value. The
    // exit below sweeps this cut's displayed book and marks at this cut's
    // Official Mark, so the basis mid − M is this cut's too; the memory part
    // is its expectation at the operating end under the response's own
    // closed affine law, cᵀΦ(L)e^{D(T−t)}h_t. Without a published response
    // there is no prediction coordinate: no row has a point value in it
    // (Unknown at the rows), nothing was credited and nothing is removed.
    let basis_per_lot = match price_response
        .filter(|response| response.market_parameters_sha256 == model.market.parameters_sha256)
    {
        Some(response) => {
            let contract = &state.config.contract;
            let units = contract.units();
            let touch = state.external_touch()?;
            let scale = Interval::from_integer(10_i128.pow(u32::from(contract.money_decimals)));
            let per_tick = Interval::from_integer(contract.notional(units.tick, units.lot)?).div_positive(scale)?;
            let doubled_mid = touch.bid_ticks.checked_add(touch.ask_ticks).ok_or("touch overflow")?;
            let parameters = &model.market.parameters;
            let operator = response.operator(parameters)?;
            let market = state.market.as_ref().filter(|market| market.degraded.is_none())
                .ok_or("Unknown: exit potential needs the market memory")?;
            let mut memory = market.memory.clone();
            memory.advance(parameters,
                mm_core::control::model::model_time(model.market.time_origin_ns, state.clock_ns)?)?;
            let seconds = funding.operating_end_ns.saturating_sub(state.clock_ns) as f64 / 1e9;
            let mut row = vec![0.0; operator.dimension()];
            operator.propagated_row(operator.horizon_row(), seconds, &mut row)?;
            let memory_ticks = operator.decayed(&row, &memory.h, &parameters.beta, 0.0)?;
            Interval::from_integer(i128::from(doubled_mid)).scale(0.5)?.sub(touch.mark_ticks)?
                .add(Interval::point(memory_ticks))?.mul(per_tick)?
        }
        None => Interval::point(0.0),
    };
    let disposal = DisposalLaw::at_cut(state, depth, mark_variance_point)?;
    let cutoff = state
        .config
        .mandate
        .disposal_cutoff_ns
        .ok_or("missing authorized exit cutoff")?;
    let end = funding.operating_end_ns;
    // The exit may run from the operating end until the mandate's cutoff or
    // the first settlement the continuation does not value, whichever comes
    // first: through that end it is free of Funding. When the operating end
    // was set by the review horizon this leaves a window for a remainder;
    // when it was set just before an excluded settlement only an immediate
    // exit is valued.
    let disposal_end = cutoff.min(funding.first_excluded_earliest_ns.saturating_sub(1)).max(end);
    let covers_disposal = funding.covers_funding_free_disposal(disposal_end);
    let seconds = |ns: u64| ns.saturating_sub(end) as f64 / 1e9;
    let horizon = DisposalHorizon {
        free_seconds: seconds(disposal_end),
        crossing: excluded.filter(|_| funding.first_excluded_earliest_ns <= cutoff).map(|settlement| Crossing {
            gap_seconds: seconds(funding.first_excluded_earliest_ns),
            cash_per_long_lot: settlement.cash_per_long_lot,
            after_seconds: seconds(settlement.following_ns.map_or(cutoff, |following| cutoff.min(following.saturating_sub(1)))),
        }),
    };
    let mut bounded = 0u64;
    let count = usize::try_from(lattice.end().abs_diff(*lattice.start()))
        .map_err(|_| "exit lattice exceeds address space")?.saturating_add(2);
    let bytes = count
        .saturating_mul(
            std::mem::size_of::<TerminalExitRow>() + std::mem::size_of::<TerminalExitOutcome>(),
        );
    super::super::resource_pressure::check_solver_memory(bytes)?;
    let mut rows = Vec::new();
    rows.try_reserve_exact(count)
        .map_err(|_| "exit lattice allocation refused")?;
    // Publish the contiguous component around flat. Every inventory in
    // the funded lattice is valued by the point disposal law.
    let mut sizes = if covers_disposal {
        lattice.clone().collect::<std::collections::BTreeSet<_>>()
    } else {
        std::collections::BTreeSet::new()
    };
    sizes.insert(0);
    for lots in sizes {
        let zero = Interval::point(0.0);
        let valued = (|| -> Result<TerminalExitValuation> {
            if lots == 0 {
                return Ok(TerminalExitValuation::ConditionalBranches(vec![TerminalExitOutcome {
                    probability: Interval::point(1.0),
                    net_fill_lots: (0, 0),
                    closing_mark_money_per_lot: disposal.closing_mark(),
                    mark_change_money_per_lot: zero,
                    gross_trade_cash: zero,
                    fees: zero,
                    funding: zero,
                    other_trading_cash: zero,
                    operating_costs: zero,
                    maker_notional: zero,
                    running_risk: zero,
                    requests: zero,
                    capital_seconds: zero,
                    remainder: TerminalRemainder::SettledFlat,
                }]));
            }
            let (valuation, at_bound) = disposal.row(lots, &horizon)?;
            bounded += u64::from(at_bound);
            Ok(valuation)
        })();
        let Ok(valuation) = valued else { continue };
        rows.push(TerminalExitRow {
            inventory_lots: lots,
            opening_mark_money_per_lot: opening_mark,
            arriving_potential_money: if lots == 0 {
                Interval::point(0.0)
            } else {
                basis_per_lot.mul(Interval::from_integer(i128::from(lots)))?
            },
            valuation,
        });
    }
    let flat = rows.binary_search_by_key(&0, |row| row.inventory_lots)
        .map_err(|_| "exit evidence lacks the flat boundary")?;
    let mut low = flat;
    while low > 0 && rows[low - 1].inventory_lots.checked_add(1) == Some(rows[low].inventory_lots) {
        low -= 1;
    }
    let mut high = flat;
    while high + 1 < rows.len() && rows[high].inventory_lots.checked_add(1) == Some(rows[high + 1].inventory_lots) {
        high += 1;
    }
    rows.truncate(high + 1);
    rows.drain(..low);
    if bounded > 0 {
        eprintln!("terminal disposal: {bounded} inventories valued at the protective physical bound (remainder not disposable by the authorized cutoff or before an unpriced settlement)");
    }
    Ok((
        TerminalExitScope {
            through: through.clone(),
            model_sha256: model.sha256()?,
            authorization_sha256: fingerprint(&state.config.mandate)?,
            operating_end_ns: end,
            disposal_cutoff_ns: cutoff,
            disposal_end_ns: disposal_end,
            conditional_exit_law_sha256: fingerprint(&(
                "local-retained-inventory-exit-v4", disposal.identity(), &horizon, bounded,
                through,
                end,
                &rows,
            ))?,
        },
        rows,
    ))
}

/// The next regular settlement the continuation does not value, as a
/// remainder of the exit meets it (#407 K4/K6).
pub(super) struct ExcludedSettlement {
    /// Point Funding cash per lot held long at the settlement, money
    /// (`reward::funding_cash_point`).
    pub cash_per_long_lot: f64,
    /// The regular settlement after it, earliest possible time, when known.
    pub following_ns: Option<u64>,
}

/// The time an exit remainder has, from the operating end, seconds.
#[derive(Serialize)]
struct DisposalHorizon {
    /// Until the cutoff or the first unvalued settlement, Funding-free.
    free_seconds: f64,
    crossing: Option<Crossing>,
}

#[derive(Serialize)]
struct Crossing {
    /// From the operating end to the earliest time of that settlement.
    gap_seconds: f64,
    cash_per_long_lot: f64,
    /// From the operating end to the cutoff or the settlement after it.
    after_seconds: f64,
}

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
///   E[Σ_{j≤m} dist_j ; D = d]  = cost[d][m−1] / Σ m              (m ≤ d),
/// m_d the discounted seconds with D = d. K is the largest |q| any funded
/// continuation has needed (`require`): only those inventories are ever
/// disposed; deeper depth is one cell. The cost rows are allocated only for
/// the d that occur. Peak memory per side: (K + 1) for the masses and ages
/// plus Σ_{d occurring} d ≤ K(K+1)/2 cost cells, f64; the profile of one
/// record holds at most K prefix sums per side. `changes` counts (discounted) how
/// often the side's profile changed: Σ m over it is the mean time a
/// displayed profile stands, the time between two independent draws of the
/// law (`DisposalLaw`).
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
    /// (tick atoms, lot atoms, lots tracked) of the sums.
    basis: Option<(i64, i64, usize)>,
    /// The lots the funded continuation needs tracked (`require`); None
    /// before the first solve, when nothing is observed.
    needed: Option<usize>,
    sides: [DepthSide; 2],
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
    /// cost[d][m − 1], m ≤ d, only for the d that occurred.
    cost: BTreeMap<usize, Vec<f64>>,
    changes: f64,
    forecast: Option<DepthForecast>,
    score: DepthScore,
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

#[derive(Clone)]
struct Standing {
    since_ns: u64,
    book: (u64, u64),
    own: std::collections::BTreeMap<(i64, i64), i128>,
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
            for cell in side.cost.values_mut().flatten() {
                *cell *= factor;
            }
            side.changes *= factor;
        }
        self.scale_ns = now;
    }

    /// p_d and ∂p_d/∂κ of one side at `now`, with the side's discounted
    /// mass. None without mass.
    fn law(&self, side: &DepthSide, now: u64) -> Option<(Vec<f64>, Vec<f64>, f64, f64)> {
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

    pub(super) fn score(&self) -> [DepthScore; 2] {
        [self.sides[0].score, self.sides[1].score]
    }

    pub(super) fn rate(&self) -> f64 {
        self.rate
    }

    /// Track at least `lots`: the largest |q| of the funded continuation
    /// being solved. K never shrinks (a smaller domain reads the cells it
    /// needs); growing past it rebuilds the law, since the deeper cells were
    /// merged into the old D ≥ K cell.
    pub(super) fn require(&mut self, lots: usize) {
        self.needed = Some(self.needed.map_or(lots, |needed| needed.max(lots)));
    }

    /// The lots tracked, when the law has a basis.
    pub(super) fn tracked(&self) -> Option<usize> {
        self.basis.map(|(_, _, tracked)| tracked)
    }

    /// Credit the profile that stood until this record, score a forecast
    /// whose target it reached, freeze a new one, then take the profile the
    /// record leaves standing.
    pub(super) fn observe(&mut self, after: &State) {
        let now = after.clock_ns;
        let units = after.config.contract.units();
        let Some(tracked) = self.needed else { return };
        let basis = (units.tick, units.lot, tracked);
        if self.basis != Some(basis) {
            *self = Self { basis: Some(basis), needed: Some(tracked), scale_ns: now, ..Self::default() };
            for side in &mut self.sides {
                side.seconds = vec![0.0; tracked + 1];
                side.age = vec![0.0; tracked + 1];
            }
        }
        if self.rate * self.offset(now) > MAXIMUM_SCALE_EXPONENT {
            self.fold(now);
        }
        if let Some(standing) = self.standing.take() {
            if now > standing.since_ns {
                let dt = (now - standing.since_ns) as f64 / 1e9;
                // The sojourn credited at its midpoint u.
                let middle = self.offset(standing.since_ns) + 0.5 * dt;
                let weight = dt * (self.rate * middle).exp();
                for (side, profile) in self.sides.iter_mut().zip(&standing.profiles) {
                    let Some(prefix) = profile else { continue };
                    let d = prefix.len();
                    side.seconds[d] += weight;
                    side.age[d] -= middle * weight;
                    let cost = side.cost.entry(d).or_insert_with(|| vec![0.0; d]);
                    for (sum, value) in cost.iter_mut().zip(prefix) {
                        *sum += weight * value;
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
                let Some(realized) = standing.profiles[index].as_ref().map(Vec::len) else { continue };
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
        let Ok(own) = after.own_displayed_bounds() else {
            self.standing = None;
            return;
        };
        if let Some(standing) = self.standing.as_mut()
            && standing.book == book && &standing.own == own
        {
            standing.since_ns = now;
            return;
        }
        let profiles = Self::profiles(after, own, tracked);
        if let Some(standing) = &self.standing {
            let at = self.offset(now);
            let weight = (self.rate * at).exp();
            for ((side, old), new) in self.sides.iter_mut().zip(&standing.profiles).zip(&profiles) {
                if old.is_some() && new.is_some() && old != new {
                    side.changes += weight;
                }
            }
        }
        self.standing = Some(Standing { since_ns: now, book, own: own.clone(), profiles });
    }

    /// Score one matured forecast and take the Newton step on κ.
    fn score_forecast(&mut self, index: usize, forecast: &DepthForecast, realized: usize, now: u64) {
        let score = &mut self.sides[index].score;
        score.scored = score.scored.saturating_add(1);
        if realized == forecast.standing_lots {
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
        }
    }

    /// Distances of the displayed lots from the external mid, ticks, as
    /// prefix sums, for [sell into the bids, buy from the asks]. None for
    /// both while the book is invalid, uncovered or one-sided.
    fn profiles(
        state: &State, own: &std::collections::BTreeMap<(i64, i64), i128>, tracked: usize,
    ) -> [Option<Vec<f64>>; 2] {
        let book = &state.book;
        let units = state.config.contract.units();
        let (Some(coverage), None) = (book.coverage.as_ref(), book.invalid.as_ref()) else { return [None, None] };
        if units.tick <= 0 || units.lot <= 0 {
            return [None, None];
        }
        let external = |owner: i64, price: i64, quantity: i64| {
            (i128::from(quantity) - own.get(&(owner, price)).copied().unwrap_or(0)).max(0)
        };
        let bids = || book.bids.iter().rev().take_while(|(price, _)| **price >= coverage.bid_floor)
            .map(|(&price, &quantity)| (price, external(1, price, quantity))).filter(|(_, quantity)| *quantity > 0);
        let asks = || book.asks.iter().take_while(|(price, _)| **price <= coverage.ask_ceiling)
            .map(|(&price, &quantity)| (price, external(-1, price, quantity))).filter(|(_, quantity)| *quantity > 0);
        let (Some((bid, _)), Some((ask, _))) = (bids().next(), asks().next()) else { return [None, None] };
        let mid = (bid as f64 + ask as f64) / 2.0;
        let lot = i128::from(units.lot);
        let tick = units.tick as f64;
        let side = |levels: &mut dyn Iterator<Item = (i64, i128)>, sign: f64| -> Vec<f64> {
            let mut prefix = Vec::new();
            let mut total = 0.0;
            // Atoms still needed to complete the current lot, and its product.
            let mut need = lot;
            let mut product = 0.0;
            for (price, mut quantity) in levels {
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
            prefix
        };
        [Some(side(&mut bids(), -1.0)), Some(side(&mut asks(), 1.0))]
    }
}

/// The point disposal law of the authorized exit at the operating end
/// (#407 K4/K6), from `ExitDepthLaw` at this cut and the cut's mid and
/// Official Mark.
///
/// Declared structural assumption, measured by `ExitDepthLaw`'s prospective
/// scores (its `persisted` count against the law's probability of the
/// realized D): the book the reduction meets at the operating end is a draw
/// of the discounted law, independent of the book at this cut. Further
/// approximations: a reduction that finds d < m lots fills those d and
/// retries after the mean standing time τ of a profile, against an
/// independent draw; the mid − Official Mark basis at the operating end is
/// this cut's (the basis the arriving potential removes,
/// `TerminalExitRow`); the taker fee is the account's rate on the expected
/// notional (its rounding adds at most one fee unit per fill).
///
/// For a side with P_d = P(D = d), the renewal of disposing m lots that
/// starts with a draw:
///   F(m)(1−P_0) = E[Σ_{j≤m}dist; D≥m] + Σ_{1≤d<m}(E[Σ_{j≤d}dist; D=d] + P_d F(m−d)),
///   H(m)(1−P_0) = P_0 τ + Σ_{1≤d<m} P_d (τ + H(m−d)),
///   R(m)(1−P_0) = P_0 u²m²vτ + Σ_{1≤d<m} P_d (u²(m−d)²vτ + R(m−d)),
///   C(m)(1−P_0) = P_0 c(m)τ + Σ_{1≤d<m} P_d (c(m−d)τ + C(m−d)),
/// F the expected distance cost (ticks), H the expected time to complete,
/// R the path risk (money², v the point Official Mark variance rate,
/// ticks²/s), C the margin money·seconds (c(m) the margin of m lots). A
/// remainder m left at the operating end first waits τ for its next draw:
/// its H, R, C add τ, u²m²vτ and c(m)τ.
pub(super) struct DisposalLaw {
    /// Money of one lot moving one tick.
    tick_money: f64,
    /// u·mid − M at this cut, money per lot (mid the external mid, M the
    /// Official Mark).
    basis_money: f64,
    mid_money: f64,
    /// The cut's Official Mark, money per lot: the point of the closing
    /// Mark (no Official Mark drift; the authorized operating stress bounds
    /// only the opening domain and the protective bound, not this point).
    mark_money: f64,
    taker_rate: f64,
    sides: [Option<SideLaw>; 2],
    /// Margin of m lots, money, m = 0..=K.
    margin: Vec<f64>,
    variance: Option<f64>,
    /// Ticks from the mid to the covered book's boundary on each reducing
    /// side [bid floor, ask ceiling]: the worst price a displayed sweep can
    /// reach, the protective physical bound of a forced disposal.
    boundary_ticks: [Option<f64>; 2],
    identity: String,
}

struct SideLaw {
    /// Discounted seconds with D = d, d = 0..=K (K: at least K), and their sum.
    seconds: Vec<f64>,
    total: f64,
    /// E[Σ_{j≤m} dist; D ≥ m], m = 1..=K, ticks.
    covered_cost: Vec<f64>,
    /// E[Σ_{j≤d} dist; D = d], d = 1..K, ticks.
    partial_cost: Vec<f64>,
    /// F, H, R, C of disposing m lots from a draw, m = 1..=K, and the first
    /// wait (τ, u²m²vτ, c(m)τ) of a remainder of m; None where τ, v or
    /// P_0 < 1 leaves them undefined.
    renewal: Option<(Vec<[f64; 4]>, Vec<[f64; 3]>)>,
}

impl DisposalLaw {
    fn at_cut(state: &State, law: &ExitDepthLaw, variance: Option<f64>) -> Result<Self> {
        let contract = &state.config.contract;
        let units = contract.units();
        let scale = 10_f64.powi(i32::from(contract.money_decimals));
        let tick_money = contract.notional(units.tick, units.lot)? as f64 / scale;
        let mark = state.official_mark.as_ref().ok_or("Unknown: exit valuation needs a current Official Mark")?;
        let mark_money = contract.notional(mark.price_atoms, units.lot)? as f64 / scale;
        let touch = state.external_touch()?;
        let mid_money = (touch.bid_ticks as f64 + touch.ask_ticks as f64) / 2.0 * tick_money;
        let fees = contract.fee_schedule.as_ref().filter(|fees| fees.usable_at(state.clock_ns / 1_000_000))
            .ok_or("Unknown: exit valuation lacks an eligible fee schedule")?;
        let taker_rate = fees.taker_fee_millibp as f64 / mm_core::contracts::FEE_RATE_DENOMINATOR as f64;
        let tracked = law.tracked().ok_or("Unknown: the displayed depth law has no observations yet")?;
        let margin_atoms = mark.margin_atoms()?;
        let margin = (0..=tracked).map(|lots| -> Result<f64> {
            let quantity = i64::try_from(lots).ok().and_then(|lots| lots.checked_mul(units.lot))
                .ok_or("exit margin quantity overflow")?;
            Ok(contract.required_margin(contract.notional(margin_atoms, quantity)?)? as f64 / scale)
        }).collect::<Result<Vec<f64>>>()?;
        let variance = variance.filter(|rate| rate.is_finite() && *rate >= 0.0);
        let mut sides = [None, None];
        if law.basis == Some((units.tick, units.lot, tracked)) && law.needed == Some(tracked) {
            for (slot, side) in sides.iter_mut().zip(&law.sides) {
                // Ratios of sums stored relative to the same t₀: the common
                // discount factor cancels.
                let total: f64 = side.seconds.iter().sum();
                if !(total > 0.0) {
                    continue;
                }
                let mass: Vec<f64> = side.seconds.iter().map(|seconds| seconds / total).collect();
                let mut covered_cost = vec![0.0; tracked + 1];
                for (&d, costs) in &side.cost {
                    for (m, cost) in costs.iter().enumerate().take(d) {
                        covered_cost[m + 1] += cost / total;
                    }
                }
                let partial_cost: Vec<f64> = (0..=tracked)
                    .map(|d| side.cost.get(&d).and_then(|costs| costs.last()).map_or(0.0, |cost| cost / total)).collect();
                let stand = (side.changes > 0.0).then(|| total / side.changes);
                let renewal = match (stand, variance) {
                    (Some(tau), Some(v)) if mass[0] < 1.0 => {
                        let keep = 1.0 - mass[0];
                        let exposure = |lots: usize| tick_money * tick_money * (lots * lots) as f64 * v * tau;
                        let mut values: Vec<[f64; 4]> = vec![[0.0; 4]; tracked + 1];
                        for m in 1..=tracked {
                            let mut f = covered_cost[m];
                            let mut h = mass[0] * tau;
                            let mut r = mass[0] * exposure(m);
                            let mut c = mass[0] * margin[m] * tau;
                            for d in 1..m {
                                let rest = values[m - d];
                                f += partial_cost[d] + mass[d] * rest[0];
                                h += mass[d] * (tau + rest[1]);
                                r += mass[d] * (exposure(m - d) + rest[2]);
                                c += mass[d] * (margin[m - d] * tau + rest[3]);
                            }
                            values[m] = [f / keep, h / keep, r / keep, c / keep];
                        }
                        let wait = (0..=tracked).map(|m| [tau, exposure(m), margin[m] * tau]).collect();
                        Some((values, wait))
                    }
                    _ => None,
                };
                *slot = Some(SideLaw { seconds: side.seconds.clone(), total, covered_cost, partial_cost, renewal });
            }
        }
        let identity = fingerprint(&("exit-depth-law-v2-independent-draw-at-operating-end", &law.basis,
            law.rate, law.sides.iter().map(|side| (&side.seconds, &side.cost, side.changes,
                (side.score.scored, side.score.impossible, side.score.log_score, side.score.probability, side.score.persisted)))
                .collect::<Vec<_>>(),
            mark.price_atoms, touch.bid_ticks, touch.ask_ticks, fees.taker_fee_millibp, variance))?;
        let mid_ticks = (touch.bid_ticks as f64 + touch.ask_ticks as f64) / 2.0;
        let boundary_ticks = state.book.coverage.as_ref().filter(|_| state.book.invalid.is_none())
            .map_or([None, None], |coverage| [
                Some(mid_ticks - coverage.bid_floor as f64 / units.tick as f64),
                Some(coverage.ask_ceiling as f64 / units.tick as f64 - mid_ticks),
            ]);
        Ok(Self {
            tick_money, basis_money: mid_money - mark_money, mid_money, mark_money, taker_rate, sides, margin, variance,
            boundary_ticks, identity,
        })
    }

    /// The closing Mark of every branch: the cut's Official Mark point.
    fn closing_mark(&self) -> Interval {
        Interval::point(self.mark_money)
    }

    fn identity(&self) -> &str {
        &self.identity
    }

    /// The branches of reducing `lots` at the operating end, and whether a
    /// remainder was valued at the protective physical bound. Every branch
    /// is a point: its probability, fills, cash and fees; the remainder of a
    /// partial fill carries its expected disposal value relative to the
    /// closing Mark.
    ///
    /// The remainder's real course (expected completion C = first wait τ +
    /// H(m)): it completes inside the Funding-free time when C fits there.
    /// Otherwise, when the first unvalued settlement falls inside its first
    /// wait (the operating end set just before it), it holds its m lots
    /// through that settlement, paying the settlement's point Funding cash
    /// on them (declared: held with certainty, the settlement comes before
    /// the first redraw), and continues by the same law until the cutoff or
    /// the settlement after. Only when C does not fit the time it has is it
    /// valued at the protective physical bound: held to the end of that time
    /// and swept there at the covered book's boundary price. Unknown only
    /// without depth evidence for the reducing side, or without the renewal
    /// law and its variance point for a remainder with positive mass.
    fn row(&self, lots: i64, horizon: &DisposalHorizon) -> Result<(TerminalExitValuation, bool)> {
        let closing_mark = self.closing_mark();
        let k = usize::try_from(lots.unsigned_abs()).map_err(|_| "exit inventory overflow")?;
        let sign = lots.signum() as f64;
        let side = usize::from(lots < 0);
        let law = self.sides[side].as_ref()
            .ok_or("Unknown: no displayed depth law for the reducing side")?;
        if k >= law.seconds.len() {
            return Err("Unknown: exit inventory beyond the tracked depth".into());
        }
        let u = self.tick_money;
        let zero = Interval::point(0.0);
        let point = Interval::point;
        // Cash and fee of filling `filled` lots at distance cost `cost`.
        let fill = |filled: usize, cost: f64| {
            let notional = filled as f64 * self.mid_money - sign * u * cost;
            (sign * notional, self.taker_rate * notional)
        };
        // The complement of the partial branches' own probabilities, so the
        // branches sum to one up to the rounding of that one subtraction
        // (whatever their number), and exactly to one when no mass lies
        // below k.
        let covered = 1.0 - law.seconds[..k].iter().map(|seconds| seconds / law.total).sum::<f64>();
        let mut outcomes = Vec::with_capacity(k + 1);
        let mut at_bound = false;
        if covered > 0.0 {
            let (cash, fees) = fill(k, law.covered_cost[k] / covered);
            outcomes.push(TerminalExitOutcome {
                probability: point(covered),
                net_fill_lots: (-lots, -lots),
                closing_mark_money_per_lot: closing_mark,
                mark_change_money_per_lot: zero,
                gross_trade_cash: point(cash),
                fees: point(fees),
                funding: zero, other_trading_cash: zero, operating_costs: zero, maker_notional: zero,
                running_risk: zero, requests: zero, capital_seconds: zero,
                remainder: TerminalRemainder::SettledFlat,
            });
        }
        for d in 0..k {
            if law.seconds[d] == 0.0 {
                continue;
            }
            let probability = law.seconds[d] / law.total;
            let (renewal, wait) = law.renewal.as_ref()
                .ok_or("Unknown: no completed disposal law for the remainder")?;
            let v = self.variance.ok_or("Unknown: no Official Mark variance point for the remainder")?;
            let m = k - d;
            let [cost, hold, risk, capital] = renewal[m];
            let [first_wait, first_risk, first_capital] = wait[m];
            let completion = first_wait + hold;
            // Funding on the m lots held through the unvalued settlement,
            // and the time the remainder then has.
            let (funding, available) = match &horizon.crossing {
                _ if completion <= horizon.free_seconds => (0.0, None),
                Some(crossing) if crossing.gap_seconds <= first_wait =>
                    (sign * m as f64 * crossing.cash_per_long_lot, Some(crossing.after_seconds)),
                _ => (0.0, Some(horizon.free_seconds)),
            };
            let mut remainder = ValueVector::zero();
            match available {
                Some(time) if completion > time => {
                    // Protective physical bound: held until `time`, swept
                    // at the covered boundary.
                    let worst = self.boundary_ticks[side]
                        .ok_or("Unknown: no covered book boundary for the protective bound")?;
                    let notional = m as f64 * (self.mid_money - sign * u * worst);
                    remainder.profit = point(sign * m as f64 * self.basis_money - u * m as f64 * worst
                        - self.taker_rate * notional + funding);
                    remainder.running_risk = point(u * u * (m * m) as f64 * v * time);
                    remainder.resources[mm_core::control::reward::CAPITAL_SECONDS] = point(self.margin[m] * time);
                    at_bound = true;
                }
                _ => {
                    // Relative to marking the m remaining lots at the closing Mark.
                    let later_notional = m as f64 * self.mid_money - sign * u * cost;
                    remainder.profit = point(sign * m as f64 * self.basis_money - u * cost
                        - self.taker_rate * later_notional + funding);
                    remainder.running_risk = point(first_risk + risk);
                    remainder.resources[mm_core::control::reward::CAPITAL_SECONDS] = point(first_capital + capital);
                }
            }
            let (cash, fees) = fill(d, law.partial_cost[d] / probability);
            let filled = -(lots.signum()) * d as i64;
            outcomes.push(TerminalExitOutcome {
                probability: point(probability),
                net_fill_lots: (filled, filled),
                closing_mark_money_per_lot: closing_mark,
                mark_change_money_per_lot: zero,
                gross_trade_cash: point(cash),
                fees: point(fees),
                funding: zero, other_trading_cash: zero, operating_costs: zero, maker_notional: zero,
                running_risk: zero, requests: zero, capital_seconds: zero,
                remainder: TerminalRemainder::Outstanding(Some(remainder)),
            });
        }
        if outcomes.is_empty() {
            return Err("Unknown: exit law has no branch".into());
        }
        Ok((TerminalExitValuation::ConditionalBranches(outcomes), at_bound))
    }
}
