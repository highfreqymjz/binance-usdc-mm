//! One two-sided target. Every quantity is remaining, never exchange total.
use super::{fair::Fair, select::ControlInputs, snapshot::LocalContinuation};
use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Side {
    Hold,
    Withdraw,
    Quote { price: i64, lots: i64 },
}

impl Side {
    /// A larger allowance at the same price never increases an already
    /// signed order. Withdraw and Hold have distinct execution semantics.
    pub(crate) fn covers(self, original: Self) -> bool {
        match (self, original) {
            (Self::Quote { price, lots }, Self::Quote { price: p, lots: n }) =>
                price == p && n > 0 && n <= lots,
            (Self::Hold, Self::Hold) | (Self::Withdraw, Self::Withdraw) => true,
            _ => false,
        }
    }
}

#[test]
fn revalidation_never_reprices_or_enlarges_the_signed_order() {
    let order = Side::Quote { price: 500, lots: 12 };
    assert!(Side::Quote { price: 500, lots: 13 }.covers(order));
    assert!(!Side::Quote { price: 500, lots: 11 }.covers(order));
    assert!(!Side::Quote { price: 501, lots: 12 }.covers(order));
    assert!(!Side::Hold.covers(order));
    assert!(!Side::Withdraw.covers(Side::Hold));
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioRisk {
    pub price_limits: [i64; 2],
    pub uncertainty_ticks: f64,
    pub risk_limit_lots: [i64; 2],
    pub size_factor: [f64; 2],
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub scenario_risk: Option<ScenarioRisk>,
    pub external_bounds: Option<([f64; 2], usize)>,
    pub price_ticks: [i64; 2],
    pub size_lots: [i64; 2],
    pub headroom_lots: [i64; 2],
    pub external_depth_lots: [Option<i64>; 2],
    pub joint_extra_lots: i64,
    pub inventory_lots: i64,
    pub inventory_fraction: f64,
    pub eligibility: [Eligibility; 2],
    pub fair: Fair,
    pub observed_holding_seconds: [Option<f64>; 2],
    pub risk: [super::risk::SideRisk; 2],
    pub center: f64,
    pub sides: [Side; 2],
    /// Preserve both economic targets for deferred revalidation.
    pub deferred: [Option<String>; 2],
    pub priority: [Option<Priority>; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Eligibility {
    Ready,
    Pending,
    ExternalUncertain,
    EntryUnavailable,
    TimingUnavailable,
    DepthUnavailable,
    RiskLimited,
    QueueLost,
    BelowMinimum,
    RetainPriority,
    CancelBeforeRepost,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Priority {
    pub measured_wait_ratios: Option<[f64; 2]>,
    pub keep_seconds: f64,
    pub replace_seconds: f64,
}

// A supported physical price need not have a fitted Hawkes channel.
// Beyond the model domain read only the exact level on the matched L2 cut.
fn observed(i: &ControlInputs<'_>, s: usize, ticks: i64) -> Option<i64> {
    let d = super::risk::distance(i, s, ticks)?;
    if let Some(row) = i.external_ladder.get(d) { return row[s]; }
    if !i.depth.ladder(s) { return None; }
    let sign = [1_i8, -1][s];
    let price = ticks.checked_mul(i.tick_atoms)?;
    let unit = i.contract.units().lot;
    let level = super::execution::covered_depth_lots(i.book, sign, price, unit)?;
    let [lo, hi] = i.own_bounds.map(|m| m.get(&(i64::from(sign),price)).copied().unwrap_or(0));
    if lo != hi || lo % i128::from(unit) != 0 { return None; }
    level.checked_sub(i64::try_from(lo / i128::from(unit)).ok()?).filter(|n| *n >= 0)
}

// Deleveraging and fresh participation share one order. A reducing lot
// consumes one lot of displayed depth but no new inventory budget.
fn display_lots(depth: i64, factor: f64, closing: i64, minimum: i64, maximum: i64) -> i64 {
    let cap = depth.min(maximum);
    if cap < minimum || minimum <= 0 || !(0. ..=1.).contains(&factor) { return 0; }
    let release = closing.min(cap);
    // Pure release never borrows a lot from unavailable fresh capacity.
    // Liquidity scales the observed depth, not the already priced cap.
    let fresh = ((depth - release) as f64 * factor).floor() as i64;
    let lots = release + fresh.min(cap - release);
    if lots >= minimum { lots } else { 0 }
}

#[test]
fn sizing_separates_release_from_incremental_inventory() {
    assert_eq!(display_lots(80, 0., 19, 10, 100), 19);
    assert_eq!(display_lots(80, 0., 9, 10, 100), 0);
    assert_eq!(display_lots(80, 0.5, 19, 10, 25), 25);
    assert_eq!(display_lots(80, 0.5, 0, 10, 100), 40);
    assert_eq!(display_lots(80, 0.5, 0, 10, 10), 10);
    for closing in 0..=19 {
        for maximum in 0..=24 {
            let mut previous = 0;
            for factor in [0., 0.25, 1.] {
                let n = display_lots(21, factor, closing, 5, maximum);
                assert!(n == 0 || (5..=maximum.min(21)).contains(&n));
                if factor == 0. { assert!(n <= closing); }
                if closing >= 5 && maximum >= 5 { assert!(n >= closing.min(maximum)); }
                assert!(n >= previous);
                previous = n;
            }
        }
    }
}

// Compare time to the first lot at the two actual levels. A less passive
// resting price, missing queue, or oversized obligation cannot qualify.
fn priority(
    clock: &super::fair::ServiceClock<'_>,
    i: &ControlInputs<'_>,
    f: &Fair,
    s: usize,
    price: i64,
    o: &super::execution::OrderBelief,
) -> Option<Priority> {
    if !i.contract.capabilities.amend_loses_priority
        || (if s == 0 {
            o.price_ticks >= price
        } else {
            o.price_ticks <= price
        })
    {
        return None;
    }
    let level = |p| f.ladder.get(super::risk::distance(i, s, p)?);
    let old = level(o.price_ticks)?;
    let new = level(price)?;
    let keep_seconds = old.passage(clock, s, false, o.queue_ahead_lots.as_ref()?.upper + 1.)?;
    let replace_seconds = new.passage(clock, s, true, new.projected_depth[s]? + 1.)?;
    (keep_seconds.is_finite() && replace_seconds.is_finite()).then_some(Priority {
        measured_wait_ratios: i.feedback.wait_ratios(s, f),
        keep_seconds,
        replace_seconds,
    })
}

fn passive_prices(raw: [i64;2], external: [i64;2], visible: [i64;2]) -> [i64;2] {
    [raw[0].min(external[0]).min(visible[0]), raw[1].max(external[1]).max(visible[1])]
}

#[test]
fn passive_projection_does_not_improve_or_pull_deeper_quotes_inward() {
    assert_eq!(passive_prices([101,101],[100,103],[100,103]), [100,103]);
    assert_eq!(passive_prices([101,102],[100,103],[100,103]), [100,103]);
    assert_eq!(passive_prices([99,105],[100,103],[100,103]), [99,105]);
    assert_eq!(passive_prices([101,102],[99,104],[100,103]), [99,104]);
}

pub(crate) fn target(
    i: &ControlInputs<'_>,
    c: &LocalContinuation,
    model: &super::model::Model,
    (fair, integrals): (Fair, super::fair::Integrals),
    common_price: Option<[i64; 2]>,
) -> Result<(Target, super::fair::Integrals)> {
    let clock = super::fair::ServiceClock::new(i, model, &fair, integrals)?;
    let q = i.inventory_lots;
    let bbo = i.economic_bbo.ok_or("missing passive boundaries")?;
    let top = [bbo.bid, bbo.ask];
    let lot = i.contract.units().lot;
    let tick = i.tick_atoms;
    let wealth = i.economic_wealth.ok_or("missing reconciled wealth")?.lower;
    let cash =
        i.contract.notional(tick, lot)? as f64 / 10_f64.powi(i32::from(i.contract.money_decimals));
    if !(cash > 0. && wealth > 0. && wealth.is_finite()) {
        return Err("invalid quote units".into());
    }
    let mut old = [None, None];
    for o in i.orders.iter().filter(|o| o.remaining_lots > 0) {
        if o.reduce_only
            || !matches!(o.side, -1 | 1)
            || old[usize::from(o.side < 0)].replace(o).is_some()
        {
            return Err("ambiguous working order".into());
        }
    }
    let domain = &c.inventory_boundary.inventory_lattice;
    let lo = i.lattice[0].max(*domain.start());
    let hi = i.lattice[1].min(*domain.end());
    let [low, high] = i.reachable_inventory_lots;
    let cap = [
        hi.saturating_sub(high).max(0),
        low.saturating_sub(lo).max(0),
    ];
    let bound = if q >= 0 {
        hi.max(0)
    } else {
        lo.saturating_neg().max(0)
    };
    let x = (q as f64 / bound.max(1) as f64).clamp(-1., 1.);
    // Closing demand already accounts for inventory. Across zero, never
    // give fresh exposure the reducing leg's participation boost.
    let inventory_factor = [1. - x.max(0.), 1. + x.min(0.)];
    let held = old.map(|o| o.map_or(0, |o| o.remaining_lots));
    let before = [high.saturating_sub(held[0]), low.saturating_neg().saturating_sub(held[1])];
    let (center, mut risk) = super::risk::assess(
        &clock,
        i,
        &fair,
        old,
        [hi, lo.saturating_neg()],
        cash,
        wealth,
    )?;
    // Project onto the passive external ladder before pricing service or inventory.
    let bid = (center - risk[0].half_width).floor();
    let ask = (center + risk[1].half_width).ceil();
    if !(bid >= 1. && ask >= bid && ask < (1_u64 << 53) as f64) {
        return Err("quote grid out of range".into());
    }
    let mut prices = passive_prices([bid as i64,ask as i64],
        [i.touch.bid_ticks,i.touch.ask_ticks],[top[0]/tick,top[1]/tick]);
    if let Some(o) = old[1] {
        prices[0] = prices[0].min(o.price_ticks - 1);
    }
    if let Some(o) = old[0] {
        prices[1] = prices[1].max(o.price_ticks.checked_add(1).ok_or("price overflow")?);
    }
    if let Some(limit) = common_price {
        prices[0] = prices[0].min(limit[0]);
        prices[1] = prices[1].max(limit[1]);
    }
    if prices[0] >= prices[1] {
        return Err("crossed passive quotes".into());
    }
    let keep = if old.iter().any(Option::is_some) {
        super::risk::keep_risk(i, &fair, &risk)
    } else { risk };
    let closing = before.map(|x| x.saturating_neg().max(0));
    let can_keep = [0usize, 1].map(|s| {
        let Some(o) = old[s] else { return false };
        let boundary = center - [1., -1.][s] * keep[s].half_width;
        let safe = (o.price_ticks as f64 - boundary) * [1., -1.][s] <= 0.
            && held[s] <= super::risk::priced_lots(&keep, s, before[s], o.price_ticks, &fair);
        let covered = o
            .price_ticks
            .checked_mul(tick)
            .is_some_and(|p| i.depth.permits(s, p, top));
        // Remainders already own a slot. Require actual price coverage,
        // but never an exact posterior or a new-order minimum for renewal.
        safe && covered && observed(i, s, o.price_ticks).is_some_and(|depth| {
            held[s] <= closing[s] || held[s] <= display_lots(depth,
                keep[s].size_factor * inventory_factor[s], closing[s], 1, risk[s].risk_limit_lots)
        })
    });
    let mut priority_checks = [None; 2];
    let mut minimum_lots = [None; 2];
    let mut size = held;
    let mut sides = [Side::Hold; 2];
    let mut eligibility = [Eligibility::Ready; 2];
    for s in 0..2 {
        if i.locked[s]
            || old[s].is_some_and(|o| !o.resting || o.command_pending)
        {
            eligibility[s] = Eligibility::Pending;
            continue;
        }
        if held[s] > closing[s] && old[s].is_some_and(super::select::invalid_queue) {
            size[s] = 0;
            sides[s] = Side::Withdraw;
            eligibility[s] = Eligibility::QueueLost;
            continue;
        }
        if risk[s].risk_limit_lots == 0 {
            size[s] = 0;
            sides[s] = Side::Withdraw;
            eligibility[s] = Eligibility::RiskLimited;
            continue;
        }
        // Repairing a vacant peer must not depend on a discretionary
        // amendment. A retained order still goes through peer_limit below.
        if can_keep[s] && (old[1-s].is_none()
            || old[s].is_some_and(|o| o.price_ticks == prices[s]))
        {
            eligibility[s] = Eligibility::RetainPriority;
            continue;
        }
        if !fair.entry_clock_supported[s] {
            eligibility[s] = Eligibility::TimingUnavailable;
            continue;
        }
        if !i.entry[s] {
            eligibility[s] = Eligibility::EntryUnavailable;
            continue;
        }
        let price = prices[s].checked_mul(tick).ok_or("price overflow")?;
        let anchored = old[s].is_none() && price == top[s] && i.depth.post_anchor(s).is_some();
        if !anchored && !i.depth.permits(s, price, top) {
            eligibility[s] = Eligibility::DepthUnavailable;
            continue;
        }
        let limit = (i.contract.limits.max_quantity / lot)
            .saturating_sub(old[s].map_or(0, |o| o.filled_lots))
            .max(0)
            .min(held[s].saturating_add(cap[s]));
        let Some(depth) = observed(i, s, prices[s]) else {
            eligibility[s] = Eligibility::DepthUnavailable;
            continue;
        };
        let Ok(minimum) = i.contract.minimum_post_lots(price) else {
            eligibility[s] = Eligibility::EntryUnavailable;
            continue;
        };
        minimum_lots[s] = Some(minimum);
        let factor = risk[s].size_factor * inventory_factor[s];
        let economic_cap = super::risk::priced_lots(&risk, s, before[s], prices[s], &fair);
        let maximum = limit.min(economic_cap);
        if maximum < minimum {
            eligibility[s] = Eligibility::RiskLimited;
            continue;
        }
        size[s] = display_lots(depth, factor, closing[s], minimum, maximum);
    }
    // A known excessive resting obligation must not survive a failed
    // repricing or missing new entry evidence. Pending commands stay locked.
    for s in 0..2 {
        if matches!(sides[s], Side::Withdraw) {
            continue;
        }
        if !matches!(
            eligibility[s],
            Eligibility::Ready | Eligibility::Pending | Eligibility::RetainPriority
        ) && held[s] > 0
            && !can_keep[s]
        {
            size[s] = 0;
            sides[s] = Side::Withdraw;
        } else if held[s] > 0
            && !matches!(eligibility[s], Eligibility::Ready | Eligibility::Pending)
        {
            eligibility[s] = Eligibility::RetainPriority;
        }
    }
    // No offsetting cancellations, even if both sides change together.
    let free = (i128::from(c.maximum_gross_lots) - i128::from(q).abs() - i128::from(high)
        + i128::from(low))
    .min(i128::from(i.joint_extra_lots))
    .max(0) as i64;
    // Reserve feasible indivisible blocks before apportioning the surplus.
    // No new responsibility can exceed its own approved size.
    let mut add = [0, 1].map(|s| {
        if minimum_lots[s].is_some_and(|m| size[s] >= m)
            && (old[s].is_none() || i.contract.capabilities.amend_loses_priority)
        {
            (size[s] - held[s]).max(0)
        } else {
            0
        }
    });
    let mut need = [0, 1].map(|s| minimum_lots[s].map_or(0, |m| (m - held[s]).max(0).min(add[s])));
    let preferred = if q != 0 {
        usize::from(q > 0)
    } else {
        usize::from(
            risk[1].size_factor > risk[0].size_factor
                || (risk[1].size_factor == risk[0].size_factor && i.next_order_id % 2 == 1),
        )
    };
    let order = [preferred, 1 - preferred];
    let mut available = free;
    for s in order {
        if need[s] > available {
            need[s] = 0;
            add[s] = 0;
        } else {
            available -= need[s];
        }
    }
    let extra = [0, 1].map(|s| i128::from(add[s] - need[s]));
    let sum = extra[0] + extra[1];
    let budget = i128::from(available).min(sum);
    if sum > 0 {
        let mut share = extra.map(|a| a * budget / sum);
        if share[0] + share[1] < budget {
            let r = extra.map(|a| a * budget % sum);
            let winner = if r[0] == r[1] {
                preferred
            } else {
                usize::from(r[1] > r[0])
            };
            share[winner] += 1;
        }
        for s in 0..2 {
            need[s] += share[s] as i64;
        }
    }
    for s in 0..2 {
        if eligibility[s] != Eligibility::Ready {
            continue;
        }
        if old[s].is_none() || i.contract.capabilities.amend_loses_priority {
            size[s] = size[s].min(held[s] + need[s]);
        }
        let price = prices[s];
        let min = minimum_lots[s].ok_or("ready side lacks order minimum")?;

        // A new price can fail its own minimum after joint projection.
        // An independently safe existing generation still owns its slot.
        if size[s] < min && can_keep[s] {
            size[s] = held[s];
            eligibility[s] = Eligibility::RetainPriority;
            continue;
        }
        if can_keep[s] {
            priority_checks[s] = old[s].and_then(|o| {
                priority(
                    &clock,
                    i,
                    &fair,
                    s,
                    price,
                    o,
                )
            });
        }
        sides[s] = if priority_checks[s].is_some_and(|p| match p.measured_wait_ratios {
            Some([a, b]) => {
                // Feedback observes restricted waits through this horizon.
                let horizon = fair.horizon_ns as f64 * 1e-9;
                p.keep_seconds.min(horizon) * a <= p.replace_seconds.min(horizon) * b
            }
            None => p.keep_seconds <= p.replace_seconds,
        }) {
            eligibility[s] = Eligibility::RetainPriority;
            size[s] = held[s];
            Side::Hold
        } else if size[s] <= 0 || size[s] < min {
            eligibility[s] = Eligibility::BelowMinimum;
            size[s] = 0;
            Side::Withdraw
        } else if old[s].is_some() && !i.contract.capabilities.amend_loses_priority {
            eligibility[s] = Eligibility::CancelBeforeRepost;
            size[s] = 0;
            Side::Withdraw
        } else {
            Side::Quote {
                price,
                lots: size[s],
            }
        };
    }
    // Both legs see the same immutable pre-projection actions. If a
    // peer disappears, recompute the surviving limit from the original
    // size, never from a provisional reduction at a discarded level.
    let original = sides;
    let limit_for = |s: usize, peer: Side| {
        let r = 1 - s;
        let base = risk[s].risk_limit_lots;
        if size[s] == 0 || eligibility[s] == Eligibility::Pending
            || matches!(peer, Side::Hold)
            || (peer == Side::Withdraw && (old[r].is_none()
                || eligibility[r] == Eligibility::QueueLost))
        {
            return base;
        }
        let (terms, price) = match original[s] {
            Side::Quote { price, .. } => (&risk, price),
            Side::Hold => match old[s] {
                Some(o) => (&keep, o.price_ticks),
                None => return base,
            },
            Side::Withdraw => return base,
        };
        super::risk::peer_limit(i, &fair, &clock, terms, s, held[s], price, peer)
    };
    let mut limits = [0, 1].map(|s| limit_for(s, original[1-s]));
    let blocked = [0, 1].map(|s| match original[s] {
        Side::Quote { .. } => minimum_lots[s].is_none_or(|m| limits[s] < m),
        Side::Hold => eligibility[s] == Eligibility::RetainPriority && limits[s] < held[s],
        Side::Withdraw => false,
    });
    if blocked.contains(&true) {
        let removed = if blocked[1-preferred] { 1-preferred } else { preferred };
        let survivor = 1 - removed;
        if original[removed] != Side::Withdraw {
            limits[survivor] = limit_for(survivor, Side::Withdraw);
        }
    }
    for s in 0..2 {
        if eligibility[s] == Eligibility::Pending { continue; }
        risk[s].risk_limit_lots = limits[s];
        if size[s] <= limits[s] { continue; }
        if let Side::Quote { price, .. } = original[s]
            && minimum_lots[s].is_some_and(|min| limits[s] >= min)
        {
            size[s] = limits[s];
            sides[s] = Side::Quote { price, lots: size[s] };
        } else {
            sides[s] = Side::Withdraw;
            size[s] = 0;
            eligibility[s] = Eligibility::RiskLimited;
            priority_checks[s] = None;
        }
    }
    for s in 0..2 {
        if eligibility[s] == Eligibility::RetainPriority {
            let risk_limit_lots = risk[s].risk_limit_lots;
            risk[s] = keep[s];
            risk[s].risk_limit_lots = risk_limit_lots;
        }
    }
    Ok((Target {
        scenario_risk: None,
        external_bounds: None,
        deferred: [None, None],
        priority: priority_checks,
        price_ticks: prices,
        size_lots: size,
        headroom_lots: cap,
        external_depth_lots: [0, 1].map(|s| observed(i, s, prices[s])),
        joint_extra_lots: free,
        inventory_lots: q,
        inventory_fraction: x,
        eligibility,
        observed_holding_seconds: i.holding_by_side,
        fair,
        risk,
        center,
        sides,
    }, clock.into_integrals()))
}

/// Durations are measured on the Core booking clock. A crossing closes
/// one episode and opens the other. Never invent the age of restored lots.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Holding {
    opened: Option<u64>,
    durations: [imbl::OrdMap<u64, u64>; 2],
}
impl Holding {
    pub(crate) fn record(&mut self, before: i64, after: i64, now: u64) {
        if before.signum() == after.signum() {
            return;
        }
        if before != 0
            && let Some(start) = self.opened.take()
            && let Some(dt) = now.checked_sub(start).filter(|dt| *dt > 0)
        {
            let s = usize::from(before > 0);
            let count = self.durations[s].get(&dt).copied().unwrap_or(0);
            self.durations[s].insert(dt, count.saturating_add(1));
        }
        self.opened = (after != 0).then_some(now);
    }
    /// Conditional remaining time given survival through the current age.
    /// Restored lots with unknown age never acquire a fabricated opening.
    pub(crate) fn seconds(&self, q: i64, position: i64, now: u64) -> Option<f64> {
        if q == 0 {
            return None;
        }
        let age = if position.signum() == q.signum() {
            now.checked_sub(self.opened?)?
        } else {
            0
        };
        let mut weight = 0.;
        let mut total = 0.;
        for (&duration, &n) in self.durations[usize::from(q > 0)].iter().rev() {
            if duration <= age {
                break;
            }
            total += (duration - age) as f64 * n as f64;
            weight += n as f64;
        }
        (weight > 0.).then(|| total / weight * 1e-9)
    }
}
