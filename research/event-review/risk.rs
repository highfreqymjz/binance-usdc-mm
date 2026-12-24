//! Side order is passive bid, ask. All prices and residuals are in ticks.
use super::{
    execution::OrderBelief, fair::Fair, select::ControlInputs,
};
use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct SideRisk {
    pub touch_ticks: i64,
    /// Inventory cost coefficient, ticks per lot per second.
    pub inventory_cost_rate: f64,
    pub capital_lots: f64,
    pub opening_stress_ticks: f64,
    pub inventory_qv: f64,
    release_curve: Option<Exit>,
    pub reverse_lots_per_second: Option<f64>,
    /// Inverse mean service curve within support. None if the queue
    /// cannot be cleared there; this is not a private fill-time mean.
    pub queue_seconds: Option<f64>,
    pub queue_ahead: Option<f64>,
    /// Model clearing time only when supported. Inventory cost still
    /// charges all exposure up to censoring for an unsupported exit.
    pub release_seconds: Option<f64>,
    pub risk_limit_lots: i64,
    pub market_width: f64,
    pub uncertainty_ticks: f64,
    pub latency_ticks: f64,
    pub margin_pressure: f64,
    pub reachable_lots: f64,
    pub utilization: f64,
    pub downside_rate: f64,
    pub inventory_width: f64,
    pub half_width: f64,
    pub forecast_variance: f64,
    pub entry_supported: bool,
    pub cancel_ticks: f64,
    pub resting_uncertainty_ticks: f64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
struct Exit {
    ahead: f64,
    available: f64,
    delay_ns: u64,
    through_ns: u64,
}

impl Exit {
    // Restricted first passage of the linear interpolation of measured
    // cumulative volume. At support end we still carry all actual inventory.
    fn duration(self, lots: f64) -> f64 {
        if lots >= self.available {
            return self.through_ns as f64 * 1e-9;
        }
        (self.delay_ns as f64
            + (self.through_ns - self.delay_ns) as f64 * (lots / self.available)) * 1e-9
    }
    fn supported_time(self, lots: f64) -> Option<f64> {
        (lots.is_finite() && lots >= 0. && lots <= self.available)
            .then(|| self.duration(lots))
    }
    // C(x)/(γv) = ∫₀ˣ (x-z) τ(z) dz. Integrate the marginal
    // ∫₀ˣ τ(z) dz over the added block without subtracting two large
    // potentials. τ rises linearly until the public support is exhausted.
    fn integral(self, lo: f64, hi: f64) -> f64 {
        let end = self.through_ns as f64 * 1e-9;
        let kink = (self.available - self.ahead).max(0.);
        let initial = self.duration(self.ahead);
        let active = lo.min(kink);
        let at_lo = self.duration(self.ahead + active);
        let marginal = active * (initial + at_lo) * 0.5 + (lo - active) * end;
        let split = kink.clamp(lo, hi);
        let a = split - lo;
        let b = hi - split;
        let at_split = self.duration(self.ahead + split);
        marginal * (hi - lo) + a * a * (2. * at_lo + at_split) / 6.
            + b * (a * (at_lo + at_split) + b * end) * 0.5
    }
    fn rate(self) -> f64 {
        self.available * 1e9 / (self.through_ns - self.delay_ns) as f64
    }
}
fn exit(f: &Fair, s: usize, d: usize, order: Option<&OrderBelief>, planned: bool) -> Option<Exit> {
    let row = f.ladder.get(d)?;
    let ahead = match order {
        Some(o) => o.queue_ahead_lots.as_ref()?.upper,
        None if planned => row.projected_depth[s]?,
        None => row.public_depth[s]?,
    };
    let entering = planned && order.is_none();
    let through_ns = row.release[s].as_ref()?.through_ns;
    let delay_ns = if entering { f.side_lag_ns[s] } else { 0 };
    let available = row.exit_volume(s, entering)?;
    (through_ns > delay_ns && available > 0. && ahead.is_finite() && ahead >= 0.)
        .then_some(Exit { ahead, available, delay_ns, through_ns })
}
pub(crate) fn distance(i: &ControlInputs<'_>, s: usize, price: i64) -> Option<usize> {
    let d = if s == 0 {
        i.touch.bid_ticks.checked_sub(price)?
    } else {
        price.checked_sub(i.touch.ask_ticks)?
    };
    usize::try_from(d).ok()
}

// Carry the entire lot through the supported risk horizon unless an
// observed exit curve shortens exposure. No implied fill or synthetic rate.
fn exposure_integral(curve: Option<Exit>, horizon: f64, lo: f64, hi: f64) -> f64 {
    match curve {
        Some(e) => e.integral(lo, hi),
        None => horizon * (hi-lo) * (hi+lo) * 0.5,
    }
}

// A canceled generation contributes no rank. Charge service consumed
// during the outstanding command, cancellation and subsequent Post.
fn rejoin(
    i: &ControlInputs<'_>, f: &Fair, clock: &super::fair::ServiceClock<'_>, r: usize,
) -> Option<Exit> {
    if !i.exit_supported[r] || !i.cancel_allowed || !i.depth.sweep_touch(r) { return None; }
    let release = f.ladder.first()?.release[r].as_ref()?;
    let delay = clock.restart_ns[r]?;
    if delay >= release.through_ns { return None; }
    let mut e = exit(f, r, 0, None, false)?;
    let consumed = clock.count(release.channel, delay)? * release.lots_per_mark;
    e.available = (e.available - consumed).max(0.);
    e.ahead = e.ahead.max(i.touch.depth_lots[r] as f64);
    e.delay_ns = delay;
    (e.available > 0.).then_some(e)
}

// Reprice only the affected inventory direction against an actual
// changed exit. The original cap still applies until the peer is confirmed.
pub(super) fn peer_limit(
    i: &ControlInputs<'_>, f: &Fair, clock: &super::fair::ServiceClock<'_>,
    risk: &[SideRisk; 2], s: usize, held: i64, price: i64, minimum: Option<i64>, peer: super::quote::Side,
) -> i64 {
    let r = 1 - s;
    let reverse = match peer {
        super::quote::Side::Withdraw => rejoin(i, f, clock, r),
        super::quote::Side::Quote { price, .. } if f.entry_clock_supported[r] && !i.locked[r] =>
            distance(i, r, price).and_then(|d| exit(f, r, d, None, true)),
        super::quote::Side::Hold => return risk[s].risk_limit_lots,
        _ => None,
    };
    if reverse == risk[s].release_curve { return risk[s].risk_limit_lots; }
    let mut projected = *risk;
    projected[s].release_curve = reverse;
    let [low, high] = i.reachable_inventory_lots;
    let x = if s == 0 { high } else { low.saturating_neg() }.saturating_sub(held);
    match minimum {
        Some(m) => priced_lots(&projected, s, x, price, m, f),
        None => renewal_capacity(&projected, s, x, price, held, f),
    }
}

#[derive(Clone, Copy)]
struct MarketRisk {
    resting_supported: bool,
    entry_supported: bool,
    tail_rate: f64,
    uncertainty: f64,
    latency_ticks: f64,
    market_width: f64,
    cancel_var: f64,
    resting_uncertainty_ticks: f64,
    forecast_variance: f64,

}

// Only an unwind can release existing exposure. Charge uncertainty in
// the estimator and allow the entire favorable tilt to disappear up to
// the measured validation error. Future market movement remains in the
// latency and inventory clocks, even with a flat point forecast.
fn center_charge(reducing: bool, validation: f64, estimator: f64, signed_tilt: f64) -> f64 {
    let empirical = if reducing { validation.min(signed_tilt.max(0.)) } else { validation };
    estimator.max(empirical)
}

#[test]
fn opening_does_not_scale_on_tilt_inside_estimator_uncertainty() {
    // e8236945: the first 83-lot SOLUSDC Ask, 24.390 s after startup.
    let tilt = 6128.5 - 6124.974989970233;
    let validation = 0.483153807836719;
    let estimator = 5.247452128275052;
    for sign in [1., -1.] {
        let charge = center_charge(false, validation, estimator, sign * tilt);
        assert_eq!(charge, estimator);
        assert!(sign * tilt - charge < 0.);
        assert_eq!(center_charge(false, estimator, validation, sign * tilt), estimator);
    }
    let width = estimator + 0.057672264041690804;
    assert_eq!(super::quote::strict_passive(1, 6124.974989970233 + width, 6129).unwrap(), 6131);
}

#[test]
fn short_cover_keeps_estimator_risk_without_recharging_the_future_return() {
    let fair = 5993.500580210702;
    let validation = (1.9677488181809863_f64.powi(2)
        + (3.93538023693285 - 1.9677488181809863_f64.powi(2)) / 1.0319161694267796).sqrt();
    let estimator = 0.3225975297095712;
    let width = |reducing| center_charge(reducing, validation, estimator, fair - 5993.5)
        .max(0.151) - 0.2708;
    assert_eq!(super::quote::strict_passive(0, fair - width(false), 5993).unwrap(), 5991);
    assert_eq!(super::quote::strict_passive(0, fair - width(true), 5993).unwrap(), 5993);
    assert_eq!(center_charge(true, validation, estimator, -1.), estimator);
    assert_eq!(center_charge(true, validation, estimator, 1.), 1.);
    assert_eq!(center_charge(true, validation, estimator, 3.), validation);
    assert_eq!(center_charge(true, validation, 3., 0.), 3.);
}

// Only the cancellation clock matters for an existing order. An entry
// also needs its own clock, even for a pure closing block.
fn identified_actions(reducing: bool, common: bool, entry_null: Option<f64>) -> (bool, bool) {
    let resting = reducing || common;
    (resting, resting && entry_null.is_some_and(|x| reducing || x == 0.))
}

#[test]
fn unresolved_parameter_risk_is_local_to_exposed_actions() {
    assert_eq!(identified_actions(false, true, Some(1.)), (true, false));
    assert_eq!(identified_actions(false, false, Some(0.)), (false, false));
    assert_eq!(identified_actions(false, true, Some(0.)), (true, true));
    assert_eq!(identified_actions(true, false, Some(1.)), (true, true));
    assert_eq!(identified_actions(true, false, None), (true, false));
}

fn market_risk(
    f: &Fair,
    reducing: [bool; 2],
) -> Result<[MarketRisk; 2]> {
    let rate = (f.horizon_qv * 1e9 / f.horizon_ns as f64).max(f.error_rate);
    let cancel = f
        .timing
        .iter()
        .find(|t| t.operation == 1)
        .ok_or("missing cancellation timing")?;
    let timing_variance = |t: &super::fair::Timing| {
        (t.expected_qv + t.shift_variance).max(rate * t.mean_ns as f64 * 1e-9)
    };
    let cancel_variance = timing_variance(cancel);
    // A persistent error in the selected fair moves the center even for
    // instantaneous execution. Use the paired mean-error second moment.
    let bias2 = f.risk.validation_bias.powi(2);
    let center_error = (bias2 + (f.price_mse-bias2).max(0.) / f.effective_windows).sqrt();
    let mut uncertainty_by_side = cancel.uncertainty_ticks;
    let mut timing_risk = [0.; 2];
    let common_identified = f.risk.unresolved_sensitivity_ticks == 0.
        && cancel.unresolved_sensitivity_ticks == 0.;
    let mut entry_null = [None; 2];
    for s in 0..2 {
        if !f.entry_clock_supported[s] {
            continue;
        }
        let operation = if f.amend.ok_or("missing execution side")?[s] {
            2
        } else {
            0
        };
        let clock = f
            .timing
            .iter()
            .find(|t| t.operation == operation)
            .ok_or("missing side timing")?;
        entry_null[s] = Some(clock.unresolved_sensitivity_ticks);
        timing_risk[s] = timing_variance(clock);
        uncertainty_by_side[s] = uncertainty_by_side[s].max(clock.uncertainty_ticks[s]);
    }
    let horizon = f.horizon_ns as f64 * 1e-9;
    Ok([0usize, 1].map(|s| {
        let tail_rate = f.downside_mse[s] * 2. / horizon;
        let variance = rate.max(tail_rate);
        // Compare variances in tick² before the single conversion to ticks.
        let directional_var = (2. * f.side_lag_qv[s])
            .max(variance * f.side_lag_ns[s] as f64 * 1e-9);
        let center_error = center_charge(reducing[s], center_error, f.uncertainty_ticks,
            [1., -1.][s] * (f.price - f.mid));
        let resting_uncertainty_ticks = cancel.uncertainty_ticks[s].max(center_error);
        let uncertainty = uncertainty_by_side[s].max(center_error);
        let entry_var = directional_var.max(timing_risk[s]);
        let cancel_var = cancel_variance.max(variance * cancel.mean_ns as f64 * 1e-9);
        let latency_ticks = entry_var.max(cancel_var).sqrt();
        let market_width = uncertainty.max(latency_ticks);
        let forecast_variance = f.horizon_qv.max(f.price_mse).max(2. * f.downside_mse[s]);
        let (resting_supported, entry_supported) =
            identified_actions(reducing[s], common_identified, entry_null[s]);
        MarketRisk {
            resting_supported,
            entry_supported,
            tail_rate,
            uncertainty,
            latency_ticks,
            market_width,
            cancel_var,
            resting_uncertainty_ticks,
            forecast_variance,
        }
    }))
}

// Without a signed response on the exposed side the opposite flow
// cannot finance an entry through mid. No synthetic jump or fill rate.
fn response_stress(tilt: f64, diversity: f64, reducing: bool) -> f64 {
    if !reducing && diversity == 0. { tilt.max(0.) } else { 0. }
}

#[test]
fn one_sided_forecast_cannot_spend_the_missing_sides_tilt() {
    let tilt = 6005.695132582111 - 6005.5;
    assert_eq!(response_stress(tilt, 0., false), tilt);
    assert_eq!(response_stress(-tilt, 0., false), 0.);
    assert_eq!(response_stress(tilt, 0., true), 0.);
    assert_eq!(response_stress(tilt, 0.499397783972206, false), 0.);
}

impl SideRisk {
    pub(super) fn required_width(&self) -> f64 {
        self.market_width.max(self.opening_stress_ticks)
    }
}

/// Renewal changes the execution clock only.
pub(crate) fn keep_risk(risk: &[SideRisk; 2]) -> [SideRisk; 2] {
    [0, 1].map(|s| {
        let base = risk[s];
        let latency_ticks = base.cancel_ticks;
        let market_width = base.resting_uncertainty_ticks.max(latency_ticks);
        SideRisk {
            market_width, latency_ticks,
            uncertainty_ticks: base.resting_uncertainty_ticks,
            half_width: market_width.max(base.opening_stress_ticks) + base.inventory_width,
            ..base
        }
    })
}

fn inventory_rate(short_variance: f64, short_ns: u64, inventory_qv: f64, inventory_ns: u64) -> f64 {
    (short_variance / short_ns as f64).max(inventory_qv / inventory_ns as f64) * 1e9
}

// At capacity K with no release, marginal cost k H K must cover
// the public RMS move sqrt(v H). Use the smallest such coefficient
// consistent with log-wealth curvature. No distributional assumption,
// capacity barrier or second utilization penalty. K=0 has no exposure
// and permits no opening block, so the cost domain is the singleton {0}.
fn inventory_cost_rate(v: f64, tick_over_wealth: f64, capacity: f64, horizon: f64) -> f64 {
    if capacity == 0. { return 0.; }
    (v * tick_over_wealth).max((v / horizon).sqrt() / capacity)
}

#[test]
fn linear_release_prices_integrated_squared_inventory() {
    let e = Exit { ahead: 0., available: 40., delay_ns: 0, through_ns: 10_000_000_000 };
    // ν = 4 lots/s, hence C(12)/(γv) = 12³/(6·4).
    assert_eq!(e.integral(0., 12.), 72.);
    // For x=60, 20 lots remain at support end.
    assert!((e.integral(0., 60.) - (60_f64.powi(3)-20_f64.powi(3))/24.).abs() < 1e-9);
    let delayed = Exit { ahead: 4., available: 36., delay_ns: 1_000_000_000, ..e };
    // One second initial delay, one second of queue, then linear release.
    assert_eq!(delayed.integral(0., 12.), 216.);
}

#[test]
fn inventory_and_quote_clocks_are_compared_in_ticks_squared_per_second() {
    let rate = |short, long| inventory_rate(short, 250_000_000, long, 10_000_000_000);
    assert_eq!(rate(0.25, 10.), 1.);
    assert_eq!(rate(0.25, 20.), 2.);
    assert_eq!(rate(0.5, 1.), 2.);
}

fn block_cost(risk: &[SideRisk; 2], s: usize, x: i64, n: i64, f: &Fair) -> f64 {
    let cost = |j: usize, lo: i64, hi: i64| {
        if lo == hi { return 0.; }
        let row = &risk[j];
        row.inventory_cost_rate * exposure_integral(row.release_curve, f.inventory_horizon_ns as f64 * 1e-9,
            lo as f64, hi as f64)
    };
    let closing = x.saturating_neg().max(0);
    let filled = x.saturating_add(n);
    cost(s, x.max(0), filled.max(0)) - cost(1-s, filled.saturating_neg().max(0), closing)
}

// Price only the reachable closing prefix. A new ordinary order still
// has to meet the actual venue minimum after passive rounding.
pub(super) fn reservation_cost(
    risk: &[SideRisk; 2], s: usize, x: i64, n: i64, f: &Fair,
) -> f64 {
    let block = unwind_capacity(x, n);
    block_cost(risk, s, x, block, f) / block as f64
}

// A safe outstanding block need not be the optimizer for a fresh order.
// For concave U with U(0)=0, U(held)>0 also covers each shorter prefix.
pub(super) fn renewal_capacity(
    risk: &[SideRisk; 2], s: usize, x: i64, price: i64, held: i64, f: &Fair,
) -> i64 {
    let cap = unwind_capacity(x, risk[s].risk_limit_lots);
    if held > 0 && held <= cap {
        let net = edge(risk,s,x,price,held,f);
        if net.is_finite() && net > 0. { return held; }
    }
    priced_lots(risk,s,x,price,1,f)
}

fn gross_edge(risk: &[SideRisk; 2], s: usize, price: i64, f: &Fair) -> f64 {
    [1., -1.][s] * (f.price - price as f64)
        - risk[s].required_width()
}

pub(super) fn edge(risk: &[SideRisk; 2], s: usize, x: i64, price: i64, n: i64, f: &Fair) -> f64 {
    let b = gross_edge(risk, s, price, f);
    b * n as f64 - block_cost(risk, s, x, n, f)
}

// Concavity leaves only the two integers adjacent to the projected optimum.
// If the venue minimum binds, compare its whole block with zero.
pub(super) fn priced_lots(
    risk: &[SideRisk; 2], s: usize, x: i64, price: i64, minimum: i64, f: &Fair,
) -> i64 {
    let cap = unwind_capacity(x, risk[s].risk_limit_lots);
    let b = gross_edge(risk, s, price, f);
    if cap < minimum { return 0; }
    if x >= 0 {
        let touch = gross_edge(risk, s, risk[s].touch_ticks, f);
        return opening_lots(minimum, cap, b, touch,
            |n| block_cost(risk, s, x, n, f),
            |n| block_cost(risk, s, x.saturating_add(n), 1, f));
    }
    // A pure unwind with nonnegative gross edge releases cost up to cap.
    let net = |n| b * n as f64 - block_cost(risk, s, x, n, f);
    if cap == minimum || b >= 0. {
        let value = net(cap);
        return if value.is_finite() && value > 0. { cap } else { 0 };
    }
    integer_block(minimum, cap, net)
}

// Optimize on the legal integer domain using a single marginal price
// for every lot. Compare the whole chosen order to zero at its true price.
// Computing C(x+n+1)-C(x+n) directly avoids subtracting large utilities.
fn opening_lots(
    mut lo: i64, mut hi: i64, actual: f64, touch: f64,
    total_cost: impl Fn(i64) -> f64, next_cost: impl Fn(i64) -> f64,
) -> i64 {
    if actual <= 0. || !actual.is_finite() || !touch.is_finite() { return 0; }
    let credit = actual.min(touch);
    while lo < hi {
        let n = lo + (hi-lo)/2;
        let cost = next_cost(n);
        if !cost.is_finite() { return 0; }
        if credit > cost { lo = n + 1; } else { hi = n; }
    }
    let net = actual * lo as f64 - total_cost(lo);
    if net.is_finite() && net > 0. { lo } else { 0 }
}

#[test]
fn passive_rounding_cannot_multiply_opening_size() {
    let size = |min, actual, touch| opening_lots(min, 100, actual, touch,
        |n| 0.005 * (n as f64).powi(2), |n| 0.005 * (2*n+1) as f64);
    for (width, distance) in [(0.454, 0.5), (0.456, 1.5)] {
        assert_eq!(size(9, distance - width, 0.5 - width), 9);
    }
    assert_eq!(size(9, 0.04, 0.5), 0);
    assert_eq!(size(9, 1.2, 0.2), 20);
    assert_eq!(size(9, 0.2, 1.2), 20);
    // 5980/5982 and F=5981: external touch is 5980, not the empty 5981.
    for min in [1, 9, 20] {
        assert_eq!(size(min, 1.-0.5, 1.-0.5), 50);
    }
}

fn unwind_capacity(x: i64, cap: i64) -> i64 {
    if x < 0 { cap.min(x.saturating_neg()) } else { cap }
}

#[test]
fn ordinary_order_never_rounds_a_close_through_flat() {
    for close in [1, 8, 9, 20] {
        assert_eq!(unwind_capacity(-close, 150), close);
    }
    assert_eq!(unwind_capacity(-20, 10), 10);
    assert_eq!(unwind_capacity(0, 150), 150);
}

fn integer_block(mut lo: i64, mut hi: i64, value: impl Fn(i64) -> f64) -> i64 {
    // Discrete concavity gives a monotone marginal. Prefer less exposure
    // on a tie and compare the winning legal block against no order.
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (a, b) = (value(mid), value(mid+1));
        if !a.is_finite() || !b.is_finite() { return 0; }
        if b > a { lo = mid+1; } else { hi = mid; }
    }
    let best = value(lo);
    if best.is_finite() && best > 0. { lo } else { 0 }
}

fn reachable_room(limit: i64, before: i64, reducing: bool) -> i64 {
    let room = limit.saturating_sub(before).max(0);
    if reducing { room.min(before.saturating_neg().max(0)) } else { room }
}

#[test]
fn capacity_depends_on_current_exposure_only() {
    for turnover in [10, 100_000] {
        let mut position = 40;
        for _ in 0..turnover { position -= 1; position += 1; }
        assert_eq!(reachable_room(100, position, false), 60);
        position -= 15;
        assert_eq!(reachable_room(100, position, false), 75);
        assert_eq!(reachable_room(100, -position + 7, true), 18);
        assert_eq!(reachable_room(100, 0, true), 0);
    }
}

#[test]
fn mirrored_finite_blocks_are_monotone() {
    let curve = Some(Exit { ahead: 2., available: 15., delay_ns: 200_000_000,
        through_ns: 4_000_000_000 });
    let mut last = 0.;
    for q in 0..100 {
        let x = q as f64;
        let charge = exposure_integral(curve, 4., x, x + 3.) / 3.;
        assert!(charge >= last);
        let bid = super::quote::strict_passive(0, 1000. - charge, 999).unwrap();
        let ask = super::quote::strict_passive(1, 1000. + charge, 1001).unwrap();
        assert_eq!(bid + ask, 2000);
        last = charge;
    }
}

pub(crate) fn assess(
    clock: &super::fair::ServiceClock<'_>,
    i: &ControlInputs<'_>,
    f: &Fair,
    old: [Option<&OrderBelief>; 2],
    limits: [i64; 2],
    cash: f64,
    wealth: f64,
) -> Result<[SideRisk; 2]> {
    let q = i.inventory_lots;
    let [low, high] = i.reachable_inventory_lots;
    if low > q || high < q || !cash.is_finite() {
        return Err("invalid risk coordinates".into());
    }
    let gross = q.unsigned_abs() as f64 + high as f64 - low as f64;
    let spare = i.joint_extra_lots.max(0) as f64;
    let margin_pressure = gross / (gross + spare).max(1.);
    // The same mask selects the no-crossing capacity and the price charge.
    let unwinds = [q < 0, q > 0];
    let market = market_risk(f, unwinds)?;
    let inventory_qv = f.inventory_qv.ok_or("execution forecast missing release counts")?;
    let sides = [0usize, 1].map(|s| {
        let r = 1 - s;
        let held = old[s].map_or(0, |o| o.remaining_lots);
        let restarting = i.locked[r] || old[r].is_some_and(|o| o.command_pending
            || !o.resting);
        let reverse = match old[r] {
            _ if restarting => rejoin(i, f, clock, r),
            Some(o) if o.queue_ahead.as_ref().is_none_or(|q| q.validate().is_err()) => None,
            Some(o) => {
                distance(i, r, o.price_ticks)
                    .filter(|&d| i.depth.ladder(r) || (d == 0 && i.depth.touch()[r]))
                    .and_then(|d| exit(f, r, d, Some(o), false))
            }
            None if i.exit_supported[r] && f.entry_clock_supported[r] => exit(f, r, 0, None, true),
            _ => None,
        };
        let MarketRisk {
            resting_supported,
            entry_supported,
            tail_rate,
            uncertainty,
            latency_ticks,
            market_width,
            cancel_var,
            resting_uncertainty_ticks,
            forecast_variance,
        } = market[s];
        let exposed = if s == 0 {
            high.max(0)
        } else {
            low.saturating_neg().max(0)
        } as f64;
        let bound = limits[s].max(0) as f64;
        // G + J restores total capacity. Utilization of the current
        // working set is diagnostic only, never a second inventory charge.
        // If the lattice shrinks, existing liability still has to be priced.
        // This reference does not expand reachable_room or funding authority.
        let capital_lots = bound.min(gross + spare).max(exposed);
        let utilization = if capital_lots > 0. { exposed / capital_lots } else { 0. };
        let rate = inventory_rate(forecast_variance, f.horizon_ns, inventory_qv, f.inventory_horizon_ns);
        let inventory_cost_rate = inventory_cost_rate(
            rate, cash / wealth, capital_lots, f.inventory_horizon_ns as f64 * 1e-9,
        );
        let reducing = unwinds[s];
        let queue_time = reverse.and_then(|e| e.supported_time(e.ahead));
        let before = (if s == 0 { high } else { low.saturating_neg() }).saturating_sub(held);
        let opening_stress_ticks = response_stress(
            [1., -1.][s] * (f.price - f.mid), f.distinct_time_mass[s], reducing,
        );
        let half_width = market_width.max(opening_stress_ticks);
        let risk_limit_lots = if resting_supported && (reducing || (capital_lots > 0. && f.distinct_time_mass.iter().any(|&d| d > 0.))) {
            reachable_room(limits[s], before, reducing)
        } else { 0 };
        SideRisk {
            touch_ticks: [i.touch.bid_ticks, i.touch.ask_ticks][s],
            inventory_cost_rate,
            capital_lots,
            opening_stress_ticks,
            inventory_qv,
            release_curve: reverse,
            reverse_lots_per_second: reverse.map(Exit::rate),
            queue_seconds: queue_time,
            queue_ahead: reverse.map(|e| e.ahead),
            release_seconds: reverse.and_then(|e| e.supported_time(e.ahead + q.unsigned_abs() as f64)),
            risk_limit_lots,
            market_width,
            uncertainty_ticks: uncertainty,
            latency_ticks,
            cancel_ticks: cancel_var.sqrt(),
            resting_uncertainty_ticks,
            margin_pressure,
            reachable_lots: exposed,
            utilization,
            downside_rate: tail_rate,
            inventory_width: 0.,
            half_width,
            forecast_variance,
            entry_supported,
        }
    });
    if sides.iter().any(|s| {
            !s.half_width.is_finite()
                || !s.forecast_variance.is_finite()
                || !s.inventory_cost_rate.is_finite()
                || s.release_seconds.is_some_and(|v| !v.is_finite())
        })
    {
        return Err("nonfinite side risk".into());
    }
    Ok(sides)
}

#[test]
fn liquidation_information_changes_cost_without_setting_a_volume_quota() {
    let quick = Exit { ahead: 0., available: 100., delay_ns: 0, through_ns: 10_000_000_000 };
    let busy = Exit { ahead: 1000., ..quick };
    let cost = |curve| exposure_integral(curve, 10., 0., 20.);
    assert!(cost(Some(quick)) < cost(Some(busy)));
    assert_eq!(cost(None), 2000.);
    assert_eq!(cost(Some(busy)), cost(None));
    assert_eq!(exposure_integral(None, 10., 3., 5.), 80.);
}

#[test]
fn censoring_does_not_claim_a_completed_exit_or_remove_exposure() {
    let exit = Exit { ahead: 2., available: 10., delay_ns: 1_000_000_000, through_ns: 11_000_000_000 };
    assert_eq!(exit.supported_time(10.), Some(11.));
    assert_eq!(exit.supported_time(11.), None);
    assert_eq!(exit.duration(11.), 11.);
    assert_eq!(exit.supported_time(f64::NAN), None);
}

#[test]
fn inventory_charge_is_additive_across_queue_saturation() {
    let exit = Exit { ahead: 2., available: 10., delay_ns: 1_000_000_000, through_ns: 11_000_000_000 };
    for curve in [None, Some(exit)] {
        let charge = |a, b| exposure_integral(curve, 11., a, b);
        let parts = charge(0., 2.) + charge(2., 8.) + charge(8., 15.);
        assert!((charge(0., 15.) - parts).abs() < 1e-9);
        assert!(charge(7., 8.) <= charge(8., 9.));
    }
}

#[test]
fn exposure_matches_marginal_across_release_segments() {
    let curve = Exit { ahead: 1., available: 10., delay_ns: 1_000_000_000, through_ns: 11_000_000_000 };
    for e in [None, Some(curve), Some(Exit { ahead: 20., ..curve })] {
        {
            for z in [0_f64, 1., 3., 4., 9., 11.] {
                let y = if let Some(v) = e {
                    let active = z.min((v.available - v.ahead).max(0.));
                    active * (v.duration(v.ahead) + v.duration(v.ahead + active)) / 2.
                        + (z - active) * 11.
                } else { z * 11. };
                let delta = 1e-5;
                let derivative = exposure_integral(e, 11., z, z+delta) / delta;
                assert!((derivative - y).abs() < 0.001);
            }
        }
    }
}

#[test]
fn integer_projection_compares_block_with_zero_and_respects_capacity() {
    // Quadratic C(z) = z²/2. When b < 0 and X < 0, releasing the
    // inventory remains worthwhile up to a finite negative terminal X.
    for (x, b, min, cap, want) in [
        (-19., -0.25, 10, 50, 19), (-19., 1.75, 10, 50, 21),
        (0., 5., 10, 50, 0), (0., 5.25, 10, 50, 10),
        (2., 30., 10, 17, 17), (4., 16.5, 10, 50, 12),
    ] {
        let best = integer_block(min, cap, |n| {
            let n = n as f64;
            n * (b-x-n/2.)
        });
        assert_eq!(best, want);
    }
}

#[test]
fn inventory_projection_matches_exhaustive_legal_blocks() {
    let curve = Exit { ahead: 2., available: 10., delay_ns: 1_000_000_000, through_ns: 11_000_000_000 };
    for exit in [None, Some(curve)] {
        let cost = |a, b| exposure_integral(exit, 11., a, b);
        let mut last = 0.;
        for n in 1..=185 {
            let z = n as f64;
            let marginal = cost(z-1., z);
            assert!(marginal > last);
            assert!((cost(0., z-1.) + marginal - cost(0., z)).abs() < 1e-6);
            last = marginal;
        }
        let net = |n: i64| 500. * n as f64 - cost(0., n as f64);
        let best = integer_block(9, 180, net);
        assert!((9..180).contains(&best));
        assert!((9..=180).all(|n| net(n) <= net(best)));
    }
}

#[test]
fn frozen_bid_has_no_first_block_exception() {
    // Frozen 7dfbfa24 public release curve and pre-funding cap.
    let horizon = 7.106502774;
    let rate = inventory_rate(0.459347562995716, 339097437, 5.910308169712287, 7106502774);
    let curve = Some(Exit { ahead: 3912.154290751887, available: 6228.220255936429,
        delay_ns: 2455730, through_ns: 7106502774 });
    let k = inventory_cost_rate(rate, 2.381012611500928e-6, 175., horizon);
    let net = |n: i64| n as f64 * (0.488067520946 - 0.11541959715293695)
        - k * exposure_integral(curve, horizon, 0., n as f64);
    assert_eq!(integer_block(9, 151, net), 33);
    assert_eq!(integer_block(1, 151, net), 33);
    assert!((0..=151).all(|n| net(n) <= net(33)));
    assert!(net(151) < 0.);
}

#[test]
fn capacity_prices_one_rms_displacement_without_a_utilization_multiplier() {
    let k = inventory_cost_rate(4., 0.001, 100., 9.);
    assert!((k * 9. * 100. - 6.).abs() < 1e-12);
    assert_eq!(inventory_cost_rate(4., 0.001, 50., 9.), 2. * k);
    assert_eq!(inventory_cost_rate(4., 1., 100., 9.), 4.);
    assert_eq!(inventory_cost_rate(0., 1., 100., 9.), 0.);
    assert_eq!(inventory_cost_rate(4., 1., 0., 9.), 0.);
}
