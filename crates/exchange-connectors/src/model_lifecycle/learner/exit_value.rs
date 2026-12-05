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
    work: &mut dyn mm_core::control::inventory::SolverWork,
) -> Result<(TerminalExitScope, Vec<TerminalExitRow>)> {
    let (lattice, _) = state.funded_continuation_domain(state.clock_ns, model.support.maximum_inventory_lots)?;
    let opening_mark = state.official_mark_support_money_per_lot(model)?;
    // α(s_T) per lot, money (design K4): the step rewards carry inventory in
    // the prediction coordinate M̃ = mid + Ψ(L; h) (`kernel::PointPrice`),
    // so the inventory that arrives at the operating end has been credited
    // α(s_T) = mid_T − M_T + Ψ(L; h_T) above its Official Mark value. The
    // exit below sweeps this cut's displayed book and marks at this cut's
    // Official Mark, so the basis mid − M is this cut's too. This is the
    // boundary of the inventory reference at its representative memory.
    // A conditional arrival adjustment belongs to the arriving branch.
    // Without a published response
    // there is no prediction coordinate: no row has a point value in it
    // (Unknown at the rows), nothing was credited and nothing is removed.
    // The enclosure for the interval disposal, and the point in binary64
    // from the point inputs for the point disposal (`TerminalExitRow::
    // arriving_potential_point`): mid − M is a small difference of two
    // prices of thousands of ticks, so its point is never read back from
    // the enclosure.
    let (basis_per_lot, basis_point_per_lot) = match price_response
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
            let market = state.market.as_ref().filter(|market| market.degraded.is_none())
                .ok_or("Unknown: reference exit potential needs market features")?;
            let representative = response.representative_memory(parameters, &market.features)?;
            let memory_ticks = response.potential_ticks(parameters, &representative)?;
            let per_tick_point = contract.notional(units.tick, units.lot)? as f64 / 10_f64.powi(i32::from(contract.money_decimals));
            let point = mm_core::control::inventory::rounding_point(touch.mark_ticks)
                .map(|mark| (doubled_mid as f64 * 0.5 - mark + memory_ticks) * per_tick_point);
            (Interval::from_integer(i128::from(doubled_mid)).scale(0.5)?.sub(touch.mark_ticks)?
                .add(Interval::point(memory_ticks))?.mul(per_tick)?, point)
        }
        None => (Interval::point(0.0), Some(0.0)),
    };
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
            cash: settlement.cash.clone(),
            after_seconds: seconds(settlement.following_ns.map_or(cutoff, |following| cutoff.min(following.saturating_sub(1)))),
        }),
    };
    let disposal = DisposalLaw::at_cut(state, depth, mark_variance_point, &horizon, work)?;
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
            let (valuation, at_bound) = disposal.row(lots)?;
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
            arriving_potential_point: if lots == 0 {
                Some(0.0)
            } else {
                basis_point_per_lot.map(|basis| basis * lots as f64)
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
        eprintln!("terminal disposal: {bounded} inventories whose remainder still meets the protective physical bound with positive probability at the end of its time (authorized cutoff or an unpriced settlement)");
    }
    Ok((
        TerminalExitScope {
            through: through.clone(),
            model_sha256: model.sha256()?,
            authorization_sha256: fingerprint(&state.config.mandate)?,
            operating_end_ns: end,
            disposal_cutoff_ns: cutoff,
            disposal_end_ns: disposal_end,
            // The rows are a function of these inputs: the disposal law's
            // identity (depth law state, Mark, touch, fee, variance point,
            // horizon), the published inventories, the opening domain and
            // the arrival basis. Hashing them, not the rows, keeps the same
            // identity at a fraction of the cost.
            conditional_exit_law_sha256: fingerprint(&(
                "local-retained-inventory-exit-v6", disposal.identity(), &horizon, bounded,
                through, end, cutoff, disposal_end,
                rows.first().map(|row| row.inventory_lots), rows.last().map(|row| row.inventory_lots),
                opening_mark, basis_per_lot,
            ))?,
        },
        rows,
    ))
}

/// The lower-triangular Toeplitz operator of one draw on the remaining lots
/// m = 1..=K: the polynomial p(x) = Σ_{d<K} P(D = d) x^d, products
/// truncated at degree K (a remainder never grows).
struct DrawOperator<'a> {
    mass: &'a [f64],
}

impl DrawOperator<'_> {
    fn new(mass: &[f64]) -> DrawOperator<'_> {
        DrawOperator { mass }
    }

    /// a·b truncated at degree K.
    fn product(a: &[f64], b: &[f64], work: &mut dyn mm_core::control::inventory::SolverWork) -> Result<Vec<f64>> {
        let k = a.len();
        work.charge(k.saturating_mul(k + 1) / 2)?;
        let mut out = vec![0.0; k];
        for (i, &x) in a.iter().enumerate() {
            if x == 0.0 { continue; }
            for (o, &y) in out[i..].iter_mut().zip(b) {
                *o += x * y;
            }
        }
        Ok(out)
    }

    /// (p^n, Σ_{i<n} p^i) by binary doubling:
    /// (p^{a+b}, S_{a+b}) = (p^a p^b, S_a + p^a S_b).
    fn power_and_sum(&self, n: u64, work: &mut dyn mm_core::control::inventory::SolverWork) -> Result<(Vec<f64>, Vec<f64>)> {
        let k = self.mass.len();
        let mut one = vec![0.0; k];
        if let Some(first) = one.first_mut() { *first = 1.0; }
        let (mut power, mut sum) = (one.clone(), vec![0.0; k]);
        let (mut base_power, mut base_sum) = (self.mass.to_vec(), one);
        let mut rest = n;
        while rest > 0 {
            if rest & 1 == 1 {
                let shifted = Self::product(&power, &base_sum, work)?;
                sum.iter_mut().zip(&shifted).for_each(|(s, x)| *s += x);
                power = Self::product(&power, &base_power, work)?;
            }
            rest >>= 1;
            if rest > 0 {
                let shifted = Self::product(&base_power, &base_sum, work)?;
                base_sum.iter_mut().zip(&shifted).for_each(|(s, x)| *s += x);
                base_power = Self::product(&base_power, &base_power, work)?;
            }
        }
        Ok((power, sum))
    }
}

/// The next regular settlement the continuation does not value, as a
/// remainder of the exit meets it (#407 K4/K6).
pub(super) struct ExcludedSettlement {
    /// Signed cash conditional on the inventory still held at settlement.
    pub cash: mm_core::facts::SettlementCash,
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
    cash: mm_core::facts::SettlementCash,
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
///   E[Σ_{j≤m} dist_j ; D ≥ m]  = covered[m] / Σ m,
///   E[Σ_{j≤d} dist_j ; D = d]  = partial[d] / Σ m,
/// m_d the discounted seconds with D = d. These two are all the disposal
/// reads (`DisposalLaw`), so the costs are kept as those sums over d, never
/// per (d, m): a profile with D = d adds its prefix sums to covered[1..=d]
/// and its last one to partial[d]. K is the largest |q| any funded
/// continuation has needed (`require`): only those inventories are ever
/// disposed; deeper depth is one cell. Memory per side: (K + 1) f64 for each
/// of the masses, ages, partial sums and the three covered sums (`DepthSide`);
/// the profile of one record holds at most K prefix sums per side, and one
/// credit costs O(D). `changes` counts (discounted) how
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
    /// (tick atoms, lot atoms) of the sums.
    basis: Option<(i64, i64)>,
    /// K, the lots tracked: the cells are d = 0..=K, the last one D ≥ K.
    tracked: usize,
    /// The lots the funded continuation needs tracked (`require`, applied
    /// to these observing statistics by the host); None before the first
    /// solve, when nothing is observed.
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
    valid: usize,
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
            cost_scale: vec![1.0; self.seconds.len()], valid: tracked,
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
                effective.valid = level;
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

#[derive(Clone)]
struct Standing {
    since_ns: u64,
    book: (u64, u64),
    own: std::collections::BTreeMap<(i64, i64), i128>,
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

    /// SHA-256 of the law's state from its binary64 bits, in a fixed order:
    /// basis, K, κ and its information, then per side the masses, ages,
    /// covered and partial sums, change count, truncated mass, forecast and
    /// scores. The identity of the disposal law at a cut, without the cost
    /// of serializing the cost table.
    fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        let mut number = |value: f64| hash.update(value.to_bits().to_le_bytes());
        let (tick, lot) = self.basis.unwrap_or((0, 0));
        for value in [tick as f64, lot as f64, self.tracked as f64, self.rate, self.rate_information,
            self.last_scored_ns.map_or(-1.0, |ns| ns as f64), self.scale_ns as f64]
        {
            number(value);
        }
        for side in &self.sides {
            number(side.seconds.len() as f64);
            side.seconds.iter().chain(&side.age).chain(&side.covered_exact).chain(&side.covered_spread)
                .chain(&side.covered_last).chain(&side.partial).for_each(|&value| number(value));
            number(side.changes);
            match &side.truncated {
                Some(truncated) => [1.0, truncated.level as f64, truncated.seconds, truncated.age].into_iter().for_each(&mut number),
                None => number(0.0),
            }
            match &side.forecast {
                Some(forecast) => {
                    [1.0, forecast.target_ns as f64, forecast.standing_lots as f64].into_iter().for_each(&mut number);
                    forecast.probability.iter().chain(&forecast.derivative).for_each(|&value| number(value));
                }
                None => number(0.0),
            }
            let score = side.score;
            [score.scored as f64, score.impossible as f64, score.log_score, score.probability, score.persisted as f64]
                .into_iter().for_each(&mut number);
        }
        mm_core::journal::hex(hash.finalize().as_slice())
    }

    pub(super) fn score(&self) -> [DepthScore; 2] {
        [self.sides[0].score, self.sides[1].score]
    }

    pub(super) fn rate(&self) -> f64 {
        self.rate
    }

    /// Track at least `lots`: the largest |q| of the funded continuation
    /// a solve needed. K never shrinks (a smaller domain reads the cells it
    /// needs); growing past it keeps everything learned (`grow`).
    pub(super) fn require(&mut self, lots: usize) {
        self.needed = Some(self.needed.map_or(lots, |needed| needed.max(lots)));
    }

    /// The lots tracked, when the law has a basis.
    pub(super) fn tracked(&self) -> Option<usize> {
        self.basis.map(|_| self.tracked)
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
            *self = Self { basis: Some(basis), tracked, needed: Some(tracked), scale_ns: now, ..Self::default() };
            for side in &mut self.sides {
                for cells in [&mut side.seconds, &mut side.age, &mut side.covered_exact, &mut side.covered_spread,
                    &mut side.covered_last, &mut side.partial]
                {
                    *cells = vec![0.0; tracked + 1];
                }
            }
        } else if tracked > self.tracked {
            self.grow(tracked);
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
        self.standing = Some(Standing { since_ns: now, book, own: own.clone(), tracked, profiles });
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
/// The remainder m left by the sweep at the operating end, over the time W
/// it has (`DisposalHorizon`), is the finite-horizon recursion over its
/// draws at τ, 2τ, …, n_W τ ≤ W (n_W = ⌊W/τ⌋), with r draws left:
///   V_0(m) = hold(m, W − n_W τ) + bound(m),
///   V_r(m) = hold(m, τ) + P(D ≥ m)·sweep(m | D ≥ m)
///            + Σ_{1≤d<m} P_d (sweep(d | D = d) + V_{r−1}(m − d)) + P_0 V_{r−1}(m),
/// hold(m, t) the path risk u²m²vt and margin c(m)t of holding m lots for t,
/// sweep the cash and fee of the lots a draw fills, bound(m) the protective
/// physical bound (all m swept at the covered book's boundary price), all
/// relative to marking the lots at the closing Mark. The value at the
/// operating end is V_{n_W}(m): the first wait τ, then the draws; whatever
/// is still held at W meets the bound, with its probability
/// U_r(m) = Σ_{d<m} P_d U_{r−1}(m − d), U_0 = 1.
///
/// Computation. State 0 has value 0, so on m = 1..=K the draw is the
/// lower-triangular Toeplitz operator (A V)(m) = Σ_{j≤m} P_{m−j} V(j): A is
/// the polynomial p(x) = Σ_{d<K} P_d x^d truncated at degree K, and its
/// powers are the truncated powers of p. With s(m) the step reward,
///   V_n = Σ_{i<n} A^i s + A^n V_0,   U_n = A^n 1,
/// and (p^n, Σ_{i<n} p^i) follow by binary doubling (`DrawOperator`):
/// O(K² log n) operations instead of O(n K²). At K = 345 and W = 8 h,
/// τ = 10 ms (n ≈ 2.9·10⁶, 22 doublings) that is about 22 × 4 truncated
/// products of K²/2 ≈ 6·10⁴ multiply-adds, ≈ 5·10⁶ per side, plus O(K²)
/// to apply them; all charged to the solve's work budget.
pub(super) struct DisposalLaw {
    /// Money of one lot moving one tick.
    tick_money: f64,
    mid_money: f64,
    /// The cut's Official Mark, money per lot: the point of the closing
    /// Mark (no Official Mark drift; the authorized operating stress bounds
    /// only the opening domain and the protective bound, not this point).
    mark_money: f64,
    taker_rate: f64,
    sides: [Option<SideLaw>; 2],
    identity: String,
}

struct SideLaw {
    /// Effective discounted seconds with D = d, d = 0..=K (K: at least K),
    /// and their sum.
    seconds: Vec<f64>,
    total: f64,
    /// E[Σ_{j≤m} dist; D ≥ m], m = 1..=K, ticks.
    covered_cost: Vec<f64>,
    /// E[Σ_{j≤d} dist; D = d], d = 1..K, ticks.
    partial_cost: Vec<f64>,
    /// The largest number of lots the side's law describes.
    valid: usize,
    /// The remainder values: per m = 0..=K, (profit, path risk, margin
    /// seconds, probability still held at the end of its time), with the
    /// Funding of an unvalued settlement it holds through; None without τ,
    /// a variance point or a covered boundary.
    remainder: Option<Vec<[f64; 4]>>,
}

impl DisposalLaw {
    fn at_cut(
        state: &State, law: &ExitDepthLaw, variance: Option<f64>, horizon: &DisposalHorizon,
        work: &mut dyn mm_core::control::inventory::SolverWork,
    ) -> Result<Self> {
        let contract = &state.config.contract;
        let units = contract.units();
        let scale = 10_f64.powi(i32::from(contract.money_decimals));
        let tick_money = contract.notional(units.tick, units.lot)? as f64 / scale;
        let mark = state.official_mark.as_ref().ok_or("Unknown: exit valuation needs a current Official Mark")?;
        let mark_money = state.official_mark_point_money_per_lot()?
            .ok_or("Unknown: exit valuation needs a current Official Mark")?;
        let touch = state.external_touch()?;
        let mid_ticks = (touch.bid_ticks as f64 + touch.ask_ticks as f64) / 2.0;
        let mid_money = mid_ticks * tick_money;
        let fees = contract.fee_schedule.as_ref().filter(|fees| fees.usable_at(state.clock_ns / 1_000_000))
            .ok_or("Unknown: exit valuation lacks an eligible fee schedule")?;
        let taker_rate = fees.taker_fee_millibp as f64 / mm_core::contracts::FEE_RATE_DENOMINATOR as f64;
        let tracked = law.tracked().ok_or("Unknown: the displayed depth law has no observations yet")?;
        // The tables this valuation builds, each K + 1 binary64: per side
        // the effective cells, costs, margins and the recursion's vectors.
        super::super::resource_pressure::check_solver_memory(
            (tracked + 1).saturating_mul(std::mem::size_of::<f64>()).saturating_mul(24),
        )?;
        let margin_atoms = mark.margin_atoms()?;
        let margin = (0..=tracked).map(|lots| -> Result<f64> {
            let quantity = i64::try_from(lots).ok().and_then(|lots| lots.checked_mul(units.lot))
                .ok_or("exit margin quantity overflow")?;
            Ok(contract.position_margin_at_mark(quantity, margin_atoms)? as f64 / scale)
        }).collect::<Result<Vec<f64>>>()?;
        let variance = variance.filter(|rate| rate.is_finite() && *rate >= 0.0);
        // Ticks from the mid to the covered boundary on each reducing side.
        let boundary_ticks = state.book.coverage.as_ref().filter(|_| state.book.invalid.is_none())
            .map_or([None, None], |coverage| [
                Some(mid_ticks - coverage.bid_floor as f64 / units.tick as f64),
                Some(coverage.ask_ceiling as f64 / units.tick as f64 - mid_ticks),
            ]);
        let basis_money = mid_money - mark_money;
        let mut sides = [None, None];
        if law.basis == Some((units.tick, units.lot)) {
            for (index, (slot, side)) in sides.iter_mut().zip(&law.sides).enumerate() {
                let effective = side.effective();
                // Ratios of sums stored relative to the same t₀: the common
                // discount factor cancels.
                let total: f64 = effective.seconds.iter().sum();
                if !(total > 0.0) {
                    continue;
                }
                let mass: Vec<f64> = effective.seconds.iter().map(|seconds| seconds / total).collect();
                let (covered_cost, partial_cost) = side.costs(&effective, total);
                let sign = if index == 0 { 1.0 } else { -1.0 };
                let tau = (side.changes > 0.0).then(|| total / side.changes);
                // A side whose recursion the solve budget cannot afford has
                // no remainder law: only its rows with partial mass are
                // Unknown, not the whole table.
                let remainder = (|| -> Result<Option<Vec<[f64; 4]>>> { Ok(match (tau, variance, boundary_ticks[index]) {
                    (Some(tau), Some(v), Some(worst)) if tau > 0.0 => {
                        let (window, funding) = match &horizon.crossing {
                            Some(crossing) if horizon.free_seconds < crossing.after_seconds
                                && crossing.gap_seconds <= crossing.after_seconds => (crossing.after_seconds, Some(crossing)),
                            _ => (horizon.free_seconds, None),
                        };
                        let u = tick_money;
                        // Cash less fee of filling f lots at weighted distance cost c.
                        let sweep = |f: f64, weight: f64, c: f64| sign * f * basis_money * weight - u * c
                            - taker_rate * (f * mid_money * weight - sign * u * c);
                        let hold = |m: usize, t: f64| [u * u * (m * m) as f64 * v * t, margin[m] * t];
                        let draws = (window / tau).floor();
                        let rest = (window - draws * tau).max(0.0);
                        // Per m = 1..=K (index m − 1): the reward of one step
                        // (hold for τ, then the draw's sweep) and the terminal
                        // value at W (hold the rest, then the bound).
                        let mut step = vec![[0.0; 3]; tracked];
                        let mut terminal = vec![[0.0; 3]; tracked];
                        let mut partial = 0.0;
                        work.charge(tracked.saturating_mul(4))?;
                        for m in 1..=tracked {
                            if m > 1 {
                                partial += sweep((m - 1) as f64, mass[m - 1], partial_cost[m - 1]);
                            }
                            let covered = 1.0 - mass[..m].iter().sum::<f64>();
                            let [risk, capital] = hold(m, tau);
                            step[m - 1] = [sweep(m as f64, covered, covered_cost[m]) + partial, risk, capital];
                            let [risk, capital] = hold(m, rest);
                            let notional = m as f64 * (mid_money - sign * u * worst);
                            terminal[m - 1] = [sign * m as f64 * basis_money - u * m as f64 * worst - taker_rate * notional, risk, capital];
                        }
                        // V_n = S_n·step + A^n·terminal, U_n = A^n·1 with A the
                        // lower-triangular Toeplitz operator of p(x) = Σ_{d<K} P_d x^d
                        // (`DrawOperator`), n = ⌊W/τ⌋ draws.
                        let draws = if draws >= u64::MAX as f64 { u64::MAX } else { draws as u64 };
                        let (power, sum) = DrawOperator::new(&mass[..tracked]).power_and_sum(draws, work)?;
                        work.charge(tracked.saturating_mul(tracked).saturating_mul(4))?;
                        let mut values = vec![[0.0; 4]; tracked + 1];
                        for m in 1..=tracked {
                            let mut value = [0.0; 4];
                            for j in 1..=m {
                                let (s, a) = (sum[m - j], power[m - j]);
                                for c in 0..3 {
                                    value[c] += s * step[j - 1][c] + a * terminal[j - 1][c];
                                }
                                value[3] += a;
                            }
                            values[m] = value;
                        }
                        if let Some(crossing) = funding {
                            // At a coincident timestamp settle on the inventory before the draw.
                            let earlier = ((crossing.gap_seconds / tau).ceil() - 1.0).max(0.0) as u64;
                            let (remaining, _) = DrawOperator::new(&mass[..tracked])
                                .power_and_sum(earlier.min(draws), work)?;
                            work.charge(tracked.saturating_mul(tracked))?;
                            for (m, value) in values.iter_mut().enumerate() {
                                for j in 1..=m {
                                    let lots = if index == 0 { j as i64 } else { -(j as i64) };
                                    value[0] += remaining[m - j] * crossing.cash.at(lots);
                                }
                            }
                        }
                        Some(values)
                    }
                    _ => None,
                }) })().unwrap_or_else(|reason| {
                    eprintln!("terminal disposal: no remainder law for side {index} within the solve budget: {reason}");
                    None
                });
                *slot = Some(SideLaw { seconds: effective.seconds, total, covered_cost, partial_cost, valid: effective.valid, remainder });
            }
        }
        // Every input the rows read beyond the rows' own range (see
        // `rows`): the depth law's state (with κ, K, the truncated mass,
        // forecasts and scores), the contract (units, money scale, margin
        // rules), the Official Mark (its price and the margin price), the
        // external touch, the covered book boundary of the protective bound,
        // the taker fee, the variance point, the horizon (Funding-free time,
        // the unvalued settlement's gap, point cash and time after it), and
        // what the solve budget let each side compute.
        let computed: Vec<Option<(usize, bool)>> = sides.iter()
            .map(|side| side.as_ref().map(|side: &SideLaw| (side.valid, side.remainder.is_some()))).collect();
        let identity = fingerprint(&("exit-depth-law-v7-native-mark-economic-margin", law.digest(),
            contract, mark.exact_atoms()?, margin_atoms, touch.bid_ticks, touch.ask_ticks,
            state.book.coverage.as_ref().map(|coverage| (coverage.bid_floor, coverage.ask_ceiling)),
            state.book.invalid.is_some(), fees.taker_fee_millibp, variance, horizon, computed))?;
        Ok(Self { tick_money, mid_money, mark_money, taker_rate, sides, identity })
    }

    /// The closing Mark of every branch: the cut's Official Mark point.
    fn closing_mark(&self) -> Interval {
        Interval::point(self.mark_money)
    }

    fn identity(&self) -> &str {
        &self.identity
    }

    /// The branches of reducing `lots` at the operating end, and whether a
    /// remainder still meets the protective physical bound with positive
    /// probability. Every branch is a point: its probability, fills, cash
    /// and fees; the remainder of a partial fill carries its value from the
    /// window-truncated recursion (`DisposalLaw`), relative to the closing
    /// Mark. Unknown only without depth evidence for the reducing side or
    /// beyond the lots its law describes, or without the recursion (τ, a
    /// variance point, a covered boundary) for a remainder with positive
    /// mass.
    fn row(&self, lots: i64) -> Result<(TerminalExitValuation, bool)> {
        let closing_mark = self.closing_mark();
        let k = usize::try_from(lots.unsigned_abs()).map_err(|_| "exit inventory overflow")?;
        let sign = lots.signum() as f64;
        let law = self.sides[usize::from(lots < 0)].as_ref()
            .ok_or("Unknown: no displayed depth law for the reducing side")?;
        if k > law.valid || k >= law.seconds.len() {
            return Err("Unknown: exit inventory beyond the lots the depth law describes".into());
        }
        let u = self.tick_money;
        let zero = Interval::point(0.0);
        let point = Interval::point;
        // Cash and fee of filling `filled` lots at distance cost `cost`.
        let fill = |filled: usize, cost: f64| {
            let notional = filled as f64 * self.mid_money - sign * u * cost;
            (sign * notional, self.taker_rate * notional)
        };
        // Branch probabilities on the grid of binary64's unit in the last
        // place of one, ε = 2⁻⁵²: each partial branch is its rounded number
        // of units and the complete fill takes the units left, so the
        // branches are exact binary64 values summing to exactly one, each
        // within ε/2 of its own mass (and a branch below ε/2 is dropped).
        let units = (1u64 << f64::MANTISSA_DIGITS.saturating_sub(1)) as f64;
        let mut grid: Vec<u64> = law.seconds[..k].iter()
            .map(|seconds| (seconds / law.total * units).round() as u64).collect();
        let whole = units as u64;
        let mut partial: u64 = grid.iter().sum();
        // Rounding can overshoot the whole only by the partial branches'
        // half units; take the excess off the largest of them.
        while partial > whole {
            let (largest, _) = grid.iter().enumerate().max_by_key(|(_, units)| **units)
                .ok_or("exit branch grid is empty")?;
            let excess = (partial - whole).min(grid[largest]);
            grid[largest] -= excess;
            partial -= excess;
        }
        let covered = (whole - partial) as f64 / units;
        let mut outcomes = Vec::with_capacity(k + 1);
        let mut at_bound = false;
        if covered > 0.0 {
            // Conditional on D ≥ k, from the cells' own mass.
            let covered_mass = 1.0 - law.seconds[..k].iter().sum::<f64>() / law.total;
            let (cash, fees) = fill(k, if covered_mass > 0.0 { law.covered_cost[k] / covered_mass } else { 0.0 });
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
            if grid[d] == 0 {
                continue;
            }
            let probability = grid[d] as f64 / units;
            let values = law.remainder.as_ref()
                .ok_or("Unknown: no disposal recursion for the remainder")?;
            let [profit, risk, capital, held] = values[k - d];
            at_bound |= held > f64::EPSILON;
            let mut remainder = ValueVector::zero();
            remainder.profit = point(profit);
            remainder.running_risk = point(risk);
            remainder.resources[mm_core::control::reward::CAPITAL_SECONDS] = point(capital);
            // Conditional on D = d, from the cell's own mass.
            let (cash, fees) = fill(d, law.partial_cost[d] * law.total / law.seconds[d]);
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
}
