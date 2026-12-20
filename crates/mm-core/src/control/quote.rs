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
pub struct Target {
    pub price_ticks: [i64; 2],
    pub size_lots: [i64; 2],
    pub renewal_premium_ticks: [f64; 2],
    pub renewal_lots: [Option<i64>; 2],
    pub entry_lots: [Option<i64>; 2],
    pub headroom_lots: [i64; 2],
    pub joint_extra_lots: i64,
    pub inventory_lots: i64,
    pub eligibility: [Eligibility; 2],
    pub fair: Fair,
    pub risk: [super::risk::SideRisk; 2],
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
    EntryUnavailable,
    TimingUnavailable,
    DepthUnavailable,
    ResponseUnavailable,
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

enum QueueComparison {
    OnlyCurrent,
    Both(Priority),
}

// Called only for a safe incumbent and a strictly more aggressive
// replacement. Inside the quoted spread or at touch, price priority is
// observable directly. Outside the forecast grid we cannot price the
// benefit of chasing a deeper level at the expense of FIFO.
fn preserve_deep_rank(loses_rank: bool, closing: i64, distance: Option<usize>, levels: usize) -> bool {
    loses_rank && closing == 0 && distance.is_some_and(|d| d > 0 && d >= levels)
}

#[test]
fn unsupported_inward_chase_does_not_displace_a_safe_opening_order() {
    // d327c02c: 33 proposed moves to depth one with only touch modeled.
    assert!(preserve_deep_rank(true, 0, Some(1), 1));
    assert!(!preserve_deep_rank(true, 9, Some(1), 1));
    assert!(!preserve_deep_rank(true, 0, Some(0), 1));
    assert!(!preserve_deep_rank(true, 0, Some(1), 2));
    assert!(!preserve_deep_rank(false, 0, Some(1), 1));
}

fn priority(
    clock: &super::fair::ServiceClock<'_>,
    i: &ControlInputs<'_>,
    f: &Fair,
    s: usize,
    price: i64,
    o: &super::execution::OrderBelief,
) -> Option<QueueComparison> {
    if !i.contract.capabilities.amend_loses_priority || !i.depth.ladder(s) {
        return None;
    }
    let level = |p| f.ladder.get(super::risk::distance(i, s, p)?);
    let old = level(o.price_ticks)?;
    let keep_seconds = old.passage(clock, s, false, o.queue_ahead_lots.as_ref()?.upper + 1.)?;
    if !keep_seconds.is_finite() { return None; }
    // Do not erase an identified first passage just because the new
    // depth or replacement clock cannot support a comparison.
    let Some(replace_seconds) = level(price).and_then(|new|
        new.passage(clock, s, true, new.projected_depth[s]? + 1.)
    ).filter(|t| t.is_finite()) else { return Some(QueueComparison::OnlyCurrent) };
    Some(QueueComparison::Both(Priority {
        measured_wait_ratios: i.feedback.wait_ratios(s, f),
        keep_seconds,
        replace_seconds,
    }))
}

// Pre-reserve each feasible minimum. Closing demand beyond that minimum
// also consumes gross resources, but precedes every discretionary increase.
fn allocate(free: i64, demand: [i64;2], minimum: [i64;2], release: [i64;2], first: usize) -> [i64;2] {
    // When the entire incremental demand fits, projection is the identity.
    if i128::from(demand[0]) + i128::from(demand[1]) <= i128::from(free) {
        return demand;
    }
    let mut left = free;
    let mut amount = [0;2];
    let mut eligible = demand;
    for s in [first,1-first] {
        if minimum[s] > left {
            eligible[s] = 0;
        } else {
            amount[s] = minimum[s];
            left -= minimum[s];
        }
    }
    for s in [first,1-first] {
        let close = (release[s].min(eligible[s]) - amount[s]).clamp(0,left);
        amount[s] += close;
        left -= close;
    }
    let extra = [0,1].map(|s| i128::from(eligible[s] - amount[s]));
    let sum = extra[0] + extra[1];
    if sum != 0 {
        for s in 0..2 {
            amount[s] += (extra[s] * i128::from(left).min(sum) / sum) as i64;
        }
    }
    amount
}

// Project a fixed pair of prices, never search individual prices or scan
// lot pairs. Reserve legal blocks before allocating discretionary lots.
// For fixed active legs, grow both discretionary tails on one integer ray.
#[cfg(test)]
fn project_capital(
    demand: [i64; 2], minimum: [i64; 2], closing: [i64; 2], first: usize,
    fits: impl Fn([i64; 2]) -> Result<bool>,
) -> Result<[i64; 2]> {
    project_bounded(demand, minimum, closing, first, |_, _| None, fits)
}

fn project_bounded(
    demand: [i64; 2], minimum: [i64; 2], closing: [i64; 2], first: usize,
    limit: impl Fn([i64; 2], [i64; 2]) -> Option<i64>,
    fits: impl Fn([i64; 2]) -> Result<bool>,
) -> Result<[i64; 2]> {
    if fits(demand)? { return Ok(demand); }
    // The full request was just rejected on this exact account cut.
    let smaller_fits = |point| -> Result<bool> { Ok(point != demand && fits(point)?) };
    let grow = |base: [i64; 2], end: [i64; 2]| -> Result<[i64; 2]> {
        if base == end || smaller_fits(end)? { return Ok(end); }
        let delta = [0,1].map(|s| end[s] - base[s]);
        let span = delta[0].max(delta[1]);
        let point = |step: i64| [0,1].map(|s| base[s] +
            (i128::from(delta[s]) * i128::from(step) / i128::from(span)) as i64);
        let bound = limit(base, delta).unwrap_or(span);
        if bound == 0 { return Ok(base); }
        if bound < span {
            let candidate = point(bound);
            if fits(candidate)? { return Ok(candidate); }
        }
        let (mut lo, mut hi) = (0, bound);
        while hi - lo > 1 {
            let mid = lo + (hi-lo)/2;
            if fits(point(mid))? { lo = mid; } else { hi = mid; }
        }
        Ok(point(lo))
    };
    let mut base = [0; 2];
    let mut end = [0; 2];
    for s in [first, 1-first] {
        if demand[s] == 0 { continue; }
        let mut block = base;
        block[s] = minimum[s];
        if !smaller_fits(block)? { continue; }
        base = block;
        end[s] = demand[s];
    }
    // Both legal blocks now own their principal. Only the discretionary
    // remainder can be allocated to closing inventory ahead of new risk.
    let close = [0,1].map(|s| end[s].min(closing[s]).max(base[s]));
    let released = grow(base, close)?;
    if close == end { return Ok(released); }
    grow(released, end)
}

#[test]
fn mixed_capital_preserves_release_without_funding_a_flip() {
    // Short 82, a larger bid can flip to long. A mixed book reserves both
    // gross and counterquote principal while a pure unwind only needs 82.
    let reserve = project_capital([80,80], [10,10], [80,0], 0,
        |[bid,ask]| Ok(bid+ask <= 35)).unwrap();
    assert_eq!(reserve, [25,10]);
    let limit = |budget| project_capital([176,50], [10,10], [82,0], 0, |[bid,ask]| {
        let reserve = if ask == 0 && bid <= 82 { 82 } else {
            (82+bid+ask).max(2*(82+ask).max(bid-82))
        };
        Ok(reserve <= budget)
    }).unwrap();
    assert_eq!(limit(82), [82,0]);
    assert_eq!(limit(184), [84,10]);
    assert_eq!(limit(308), [176,50]);
    assert!(project_capital([176,50], [10,10], [82,0], 0,
        |_| Err("missing risk cut".into())).is_err());
}

#[test]
fn shared_capital_preserves_minimums_and_prioritizes_release() {
    let mut prior = [0,0];
    for free in 0..=180 {
        let funded = allocate(free,[80,80],[10,10],[0,19],1);
        assert!(funded[0]+funded[1] <= free);
        for s in 0..2 {
            assert!(funded[s] == 0 || (10..=80).contains(&funded[s]));
            // At the exact admission of the second minimum the first
            // gives up discretionary lots. Beyond that both are monotone.
            if free != 20 { assert!(funded[s] >= prior[s]); }
        }
        prior = funded;
    }
    assert_eq!(allocate(19,[80,80],[10,10],[0,19],1), [0,19]);
    assert_eq!(allocate(20,[80,80],[10,10],[0,19],1), [10,10]);
    assert_eq!(allocate(29,[80,80],[10,10],[0,19],1), [10,19]);
    assert_eq!(allocate(40,[70,30],[10,10],[0,0],0), [25,15]);
    assert_eq!(allocate(9,[80,80],[10,10],[0,19],1), [0,0]);
}

// Intersect both positive-block price domains before projecting onto
// the maker grid. The two widths refer to the same lots, never add them.
fn sustainable_price(s: usize, fair: f64, entry: f64, renewal: f64, maker: i64) -> Result<i64> {
    if !entry.is_finite() || !renewal.is_finite() {
        return Err("nonfinite block width".into());
    }
    strict_passive(s, fair - [1., -1.][s] * entry.max(renewal), maker)
}

#[test]
fn unwind_price_survives_renewal_before_quantity_projection() {
    // 828d2422 short 9. An entry-only bid at 6004 lost its entire
    // quantity to renewal even though the next tick cleared both costs.
    let fair = 6004.4802557000585;
    let entry = 0.21191480237499694 - 0.07126032289370104;
    let renewal = 0.16775272904719335 + 0.5 - 0.07126032289370104;
    assert_eq!(strict_passive(0, fair - entry, 6004).unwrap(), 6004);
    assert_eq!(sustainable_price(0, fair, entry, renewal, 6004).unwrap(), 6003);
    assert_eq!(sustainable_price(1, 12008. - fair, entry, renewal, 6004).unwrap(), 6005);
    assert_eq!(sustainable_price(0, fair, renewal, entry, 6004).unwrap(), 6003);
    assert_eq!(sustainable_price(0, 6004.5, 0.5, 0.5, 6004).unwrap(), 6003);
    assert!(sustainable_price(0, fair, entry, f64::NAN, 6004).is_err());
}

pub(super) fn strict_passive(s: usize, boundary: f64, maker: i64) -> Result<i64> {
    if !boundary.is_finite() || boundary.abs() >= (1_u64 << 53) as f64 {
        return Err("quote grid out of range".into());
    }
    Ok(if s == 0 { maker.min(boundary.ceil() as i64 - 1) }
       else { maker.max(boundary.floor() as i64 + 1) })
}

#[test]
fn positive_edge_inside_the_spread_stays_passive() {
    // Book 6010 / 6014. A zero edge at 6012 must round strictly out.
    assert_eq!(strict_passive(0, 6012., 6013).unwrap(), 6011);
    assert_eq!(strict_passive(1, 6012., 6011).unwrap(), 6013);
    assert_eq!(strict_passive(0, 6015.1, 6013).unwrap(), 6013);
    assert_eq!(strict_passive(1, 6008.1, 6011).unwrap(), 6011);
}

fn worth_resizing(held: f64, proposed: f64) -> bool {
    proposed.is_finite() && proposed > held
}

#[test]
fn unwind_resize_requires_strict_gain_and_funding_for_the_target() {
    assert!(!worth_resizing(2., 2.));
    assert!(!worth_resizing(2., f64::INFINITY));
    assert!(worth_resizing(2., 3.));
    // Long 154, ask already rests for nine. An optional resize must
    // not be shrunk into an unpriced replacement of those nine lots.
    let funded = |room| project_bounded([12,154], [9,154], [0,154], 1,
        |_, _| None, |lots| Ok(lots[1] <= room)).unwrap();
    assert_eq!(funded(153), [12,0]);
    assert_eq!(funded(154), [12,154]);
}

// On a fixed-price order remaining quantity is the only execution
// variable. The filled prefix cancels on both sides of the comparison.
fn entry_limit(old_price: Option<i64>, price: i64, renewal: Option<i64>, entry: i64) -> Option<i64> {
    if old_price == Some(price) { renewal.map(|n| n.min(entry)) } else { Some(entry) }
}

#[test]
fn same_price_replacement_after_failed_retention_strictly_reduces() {
    assert_eq!(entry_limit(Some(6043), 6043, None, 36), None);
    let held = 36;
    for renewal in 0..held {
        for proposed in [1, 35, 36, 37, 130] {
            let n = entry_limit(Some(6043), 6043, Some(renewal), proposed).unwrap();
            assert!(n < held && n <= proposed && n <= renewal);
            assert_eq!(entry_limit(Some(6043), 6044, Some(renewal), proposed), Some(proposed));
            assert_eq!(entry_limit(None, 6043, None, proposed), Some(proposed));
        }
    }
}

fn crossed_targets(priced: [bool; 2], prices: [i64; 2]) -> bool {
    priced == [true, true] && prices[0] >= prices[1]
}

#[test]
fn unpriced_passive_bound_does_not_veto_a_live_peer() {
    for prices in [[5983, 5983], [5984, 5982]] {
        assert!(crossed_targets([true, true], prices));
        assert!(!crossed_targets([false, true], prices));
        assert!(!crossed_targets([true, false], prices));
    }
    assert!(!crossed_targets([true, true], [5982, 5983]));
}

pub(crate) fn target(
    i: &ControlInputs<'_>,
    c: &LocalContinuation,
    model: &super::model::Model,
    (fair, integrals): (Fair, super::fair::Integrals),
    signed_prices: Option<[i64; 2]>,
) -> Result<Target> {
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
    let held = old.map(|o| o.map_or(0, |o| o.remaining_lots));
    let before = [high.saturating_sub(held[0]), low.saturating_neg().saturating_sub(held[1])];
    let closing = before.map(|x| x.saturating_neg().max(0));
    let mut risk = super::risk::assess(
        &clock,
        i,
        &fair,
        old,
        [hi, lo.saturating_neg()],
        cash,
        wealth,
    )?;
    // Price the smallest executable block at the passive boundaries.
    // Recompute the actual notional minimum once after outward rounding.
    let mut passive = [i.touch.ask_ticks.min(top[1]/tick) - 1,
        i.touch.bid_ticks.max(top[0]/tick).checked_add(1).ok_or("maker grid overflow")?];
    let rules = &i.contract.limits;
    if rules.max_price > 0 { passive[0] = passive[0].min(rules.max_price / tick); }
    let first = 1 + rules.min_price.saturating_sub(1).max(0) / tick;
    passive[1] = passive[1].max(first);
    if let Some(band) = &i.contract.price_band {
        let [lower, upper] = band.quote_bounds(i.official_mark)?;
        let unit = i128::from(tick);
        passive[0] = passive[0].min((upper / unit).min(i128::from(i64::MAX)) as i64);
        passive[1] = passive[1].max(i64::try_from((lower+unit-1)/unit).map_err(|_|"ask band overflow")?);
    }
    // A blocked side has no executable block to price. Keep its passive
    // bound for the signed cut, never inject it into the peer's valuation.
    let pending = [0, 1].map(|s| i.locked[s]
        || old[s].is_some_and(|o| !o.resting || o.command_pending));
    let priced = [0, 1].map(|s| !pending[s] && risk[s].risk_limit_lots > 0);
    let mut keep = super::risk::keep_risk(i, &fair, &risk, before);
    let mut prices = passive;
    for s in 0..2 {
        if !priced[s] { continue; }
        let reference = passive[s].max(1).checked_mul(tick).ok_or("block price overflow")?;
        let m = i.contract.minimum_maker_lots(reference, closing[s])?;
        let cost = super::risk::reservation_cost(&risk, s, before[s], m, &fair);
        // Opening increases this side's inventory potential. Closing
        // releases the opposite potential. Reuse the integral only when
        // the relevant calibrated variance is unchanged.
        let j = if before[s] < 0 { 1-s } else { s };
        let renewal_cost = if risk[j].calibrated_variance == keep[j].calibrated_variance {
            cost
        } else {
            super::risk::reservation_cost(&keep, s, before[s], m, &fair)
        };
        risk[s].inventory_width = cost;
        risk[s].half_width = risk[s].required_width(before[s]) + cost;
        keep[s].inventory_width = renewal_cost;
        keep[s].half_width = keep[s].required_width(before[s]) + renewal_cost;
        prices[s] = sustainable_price(s, fair.price, risk[s].half_width, keep[s].half_width, passive[s])?;
    }
    if let Some(o) = old[1] {
        prices[0] = prices[0].min(o.price_ticks - 1);
    }
    if let Some(o) = old[0] {
        prices[1] = prices[1].max(o.price_ticks.checked_add(1).ok_or("price overflow")?);
    }
    if let Some(limit) = signed_prices {
        prices[0] = prices[0].min(limit[0]);
        prices[1] = prices[1].max(limit[1]);
    }
    if crossed_targets(priced, prices) {
        return Err("crossed passive quotes".into());
    }
    let mut resting_room = keep.map(|r| r.risk_limit_lots);
    let mut renewal_lots = [None; 2];
    let mut entry_lots = [None; 2];
    for s in 0..2 {
        let Some(o) = old[s] else { continue };
        if !priced[s] { continue; }
        let Some(price) = o.price_ticks.checked_mul(tick) else { continue };
        if !i.depth.permits(s, price, top) { continue; }
        if before[s] >= 0 {
            let Ok(m) = i.contract.minimum_post_lots(price) else { continue };
            resting_room[s] = keep[s].sizing_room(before[s], m, fair.distinct_time_mass[s]);
        }
        renewal_lots[s] = Some(super::risk::renewal_capacity(
            &keep, s, before[s], o.price_ticks, held[s], &fair,
        ).min(resting_room[s]));
    }
    let can_keep = [0, 1].map(|s| held[s] > 0 && renewal_lots[s].is_some_and(|limit| held[s] <= limit));
    let mut priority_checks = [None; 2];
    let mut minimum_lots = [None; 2];
    let mut resize = [false; 2];
    let mut size = held;
    let mut sides = [Side::Hold; 2];
    let mut eligibility = [Eligibility::Ready; 2];
    for s in 0..2 {
        if pending[s] {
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
            eligibility[s] = if closing[s] == 0 && fair.distinct_time_mass == [0.; 2] {
                Eligibility::ResponseUnavailable
            } else { Eligibility::RiskLimited };
            continue;
        }
        // GTX reduce-only cannot change purpose through Modify. Keep the
        // original when safe, otherwise cancel before re-evaluating the slot.
        if let Some(o) = old[s] {
            let original = o.filled_lots.checked_add(o.remaining_lots).ok_or("order total overflow")?;
            let price = o.price_ticks.checked_mul(tick).ok_or("order price overflow")?;
            if rules.below_notional(price, original.checked_mul(lot).ok_or("order size overflow")?) {
                if can_keep[s] && held[s] <= closing[s] {
                    eligibility[s] = Eligibility::RetainPriority;
                } else {
                    eligibility[s] = Eligibility::CancelBeforeRepost;
                    sides[s] = Side::Withdraw;
                    size[s] = 0;
                }
                continue;
            }
        }
        // A retained lot is evidence about that lot, not a ceiling on
        // liquidating a larger position acquired on the opposite side.
        resize[s] = can_keep[s] && held[s] < closing[s]
            && i.contract.capabilities.amend_loses_priority
            && old[s].is_some_and(|o| o.price_ticks == prices[s]);
        if !resize[s] && can_keep[s] && old[s].is_some_and(|o| if s == 0 {
            o.price_ticks >= prices[s]
        } else {
            o.price_ticks <= prices[s]
        })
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
        if price <= 0 || price < rules.min_price || (rules.max_price > 0 && price > rules.max_price) {
            eligibility[s] = Eligibility::EntryUnavailable;
            continue;
        }
        if !i.depth.permits(s, price, top) {
            eligibility[s] = Eligibility::DepthUnavailable;
            continue;
        }
        let limit = (rules.max_quantity / lot)
            .saturating_sub(old[s].map_or(0, |o| o.filled_lots))
            .max(0);
        let Ok(minimum) = i.contract.minimum_maker_lots(price, closing[s]) else {
            eligibility[s] = Eligibility::EntryUnavailable;
            continue;
        };
        if old[s].is_some() && rules.below_notional(price, minimum.checked_mul(lot).ok_or("minimum overflow")?) {
            eligibility[s] = if can_keep[s] { Eligibility::RetainPriority }
                else { Eligibility::CancelBeforeRepost };
            if !can_keep[s] { sides[s] = Side::Withdraw; size[s] = 0; }
            continue;
        }
        minimum_lots[s] = Some(minimum);
        risk[s].risk_limit_lots = risk[s].sizing_room(before[s], minimum, fair.distinct_time_mass[s])
            .min(keep[s].sizing_room(before[s], minimum, fair.distinct_time_mass[s]));
        let economic_cap = super::risk::priced_lots(&risk, s, before[s], prices[s], minimum, &fair);
        // Price a same-level unwind on the entire proposed block. An
        // unsafe resting order can still only shrink at its current price.
        // A change of identity must not make a target profitable only
        // until it rests. Entry timing already covers cancel timing;
        // only a worse measured renewal premium or variance needs pricing.
        let economic_cap = if !resize[s] && economic_cap > 0
            && (keep[s].required_width(before[s]) > risk[s].required_width(before[s])
                || (before[s] >= 0 && keep[s].calibrated_variance > risk[s].calibrated_variance)
                || (before[s] < 0 && keep[1-s].calibrated_variance < risk[1-s].calibrated_variance))
        {
            economic_cap.min(super::risk::renewal_capacity(
                &keep, s, before[s], prices[s], economic_cap, &fair,
            ))
        } else { economic_cap };
        entry_lots[s] = Some(economic_cap);
        if resize[s] {
            let n = economic_cap.min(limit).min(closing[s]);
            if n > held[s] && n >= minimum {
                let renewed = super::risk::renewal_capacity(&keep, s, before[s], prices[s], n, &fair);
                renewal_lots[s] = Some(renewed.max(held[s]));
                if renewed >= n {
                    // Reserve one complete target. If funding cannot carry
                    // it, keep the old generation rather than chasing the
                    // marginal changes of the available balance.
                    minimum_lots[s] = Some(n);
                    size[s] = n;
                    continue;
                }
            }
            eligibility[s] = Eligibility::RetainPriority;
            continue;
        }
        let Some(maximum) = entry_limit(
            old[s].map(|o| o.price_ticks), prices[s], renewal_lots[s], limit.min(economic_cap),
        ) else {
            eligibility[s] = Eligibility::EntryUnavailable;
            continue;
        };
        if maximum < minimum {
            eligibility[s] = Eligibility::RiskLimited;
            continue;
        }
        size[s] = maximum;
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
    let gross_room = (i128::from(c.maximum_gross_lots) - i128::from(q).abs() - i128::from(high)
        + i128::from(low))
    .max(0) as i64;
    // Reserve feasible indivisible blocks before apportioning the surplus.
    // No new responsibility can exceed its own approved size.
    let add = [0, 1].map(|s| {
        if minimum_lots[s].is_some_and(|m| size[s] >= m)
            && (old[s].is_none() || i.contract.capabilities.amend_loses_priority)
        {
            (size[s] - held[s]).max(0)
        } else {
            0
        }
    });
    let minimum = [0, 1].map(|s| minimum_lots[s].map_or(0, |m| (m - held[s]).max(0).min(add[s])));
    let release = [0, 1].map(|s| (closing[s] - held[s]).max(0).min(add[s]));
    let preferred = if q != 0 { usize::from(q > 0) }
    else if !priced[0] || !priced[1] { usize::from(priced[1]) }
    else {
        let value = [0, 1].map(|s| super::risk::edge(&risk, s, before[s], prices[s], minimum[s] + held[s], &fair));
        usize::from(value[1] > value[0])
    };
    let need = allocate(gross_room, add, minimum, release, preferred);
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
        // Do not give up a safe queue position for an improvement that
        // would already fail the next renewal on this same market cut.
        let retain = can_keep[s] && old[s].is_some_and(|o| {
            let block = if resize[s] { [held[s], size[s]] } else { [1, 1] };
            let value = |terms, price, lots| super::risk::edge(terms, s, before[s], price, lots, &fair);
            let current = value(&keep, o.price_ticks, block[0]);
            let improved = value(&risk, price, block[1]);
            if resize[s] && !worth_resizing(current, improved) { return true; }
            let p = match priority(&clock, i, &fair, s, price, o) {
                Some(QueueComparison::Both(p)) => p,
                Some(QueueComparison::OnlyCurrent) => return true,
                None => return preserve_deep_rank(
                    i.contract.capabilities.amend_loses_priority, closing[s],
                    super::risk::distance(i, s, price), fair.ladder.len(),
                ),
            };
            priority_checks[s] = Some(p);
            let horizon = fair.horizon_ns as f64 * 1e-9;
            let mut wait = [p.keep_seconds, p.replace_seconds];
            if let Some([a,b]) = p.measured_wait_ratios {
                wait = [wait[0].min(horizon) * a, wait[1].min(horizon) * b];
            }
            // First-service time is a queue cost proxy, not time to
            // liquidate the whole order. Keep the old rank on a tie.
            current * wait[1] >= improved * wait[0]
        });
        sides[s] = if retain {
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
    let demand = sides.map(|side| match side {
        Side::Quote { lots, .. } => lots,
        _ => 0,
    });
    if demand != [0,0] {
        let floor = [0,1].map(|s| if demand[s] == 0 { 0 }
            else { minimum_lots[s].expect("quoted minimum") });
        let funded = project_bounded(demand, floor, closing, preferred,
            |base, delta| i.funding.ray_limit(prices, base, delta),
            i.funding.capacity(i.now_ns, i.next_order_id, prices,
                old.map(|o| o.map(|o| o.order_id)))?)?;
        for s in 0..2 {
            if funded[s] == demand[s] { continue; }
            if can_keep[s] && funded[s] <= held[s] {
                eligibility[s] = Eligibility::RetainPriority;
                sides[s] = Side::Hold;
                size[s] = held[s];
            } else if funded[s] == 0 {
                eligibility[s] = Eligibility::RiskLimited;
                sides[s] = Side::Withdraw;
                size[s] = 0;
            } else {
                sides[s] = Side::Quote { price: prices[s], lots: funded[s] };
                size[s] = funded[s];
            }
        }
    }
    // Both legs see the same immutable pre-projection actions. If a
    // peer disappears, recompute the surviving limit from the original
    // size, never from a provisional reduction at a discarded level.
    let original = sides;
    let limit_for = |s: usize, peer: Side| {
        let r = 1 - s;
        let base = if eligibility[s] == Eligibility::RetainPriority { resting_room[s] } else { risk[s].risk_limit_lots };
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
        let minimum = match original[s] {
            Side::Quote { .. } => Some(minimum_lots[s].expect("quoted minimum")),
            _ => None,
        };
        super::risk::peer_limit(i, &fair, &clock, terms, s, held[s], price, minimum, peer).min(base)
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
        if resize[s] && held[s] <= limits[s] {
            size[s] = held[s];
            sides[s] = Side::Hold;
            eligibility[s] = Eligibility::RetainPriority;
        } else if let Side::Quote { price, .. } = original[s]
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
        // Normalize after all projections, before Desired and the command
        // generation are derived. The filled prefix cancels in the diff.
        if let (Some(o), Side::Quote { price, lots }) = (old[s], sides[s])
            && price == o.price_ticks && lots == held[s]
        {
            if can_keep[s] {
                sides[s] = Side::Hold;
                eligibility[s] = Eligibility::RetainPriority;
            } else {
                sides[s] = Side::Withdraw;
                size[s] = 0;
                eligibility[s] = Eligibility::RiskLimited;
            }
        }
        if eligibility[s] == Eligibility::RetainPriority {
            let risk_limit_lots = risk[s].risk_limit_lots;
            risk[s] = keep[s];
            risk[s].risk_limit_lots = risk_limit_lots;
        }
    }
    Ok(Target {
        deferred: [None, None],
        priority: priority_checks,
        price_ticks: prices,
        size_lots: size,
        renewal_premium_ticks: keep.map(|r| r.selection.premium_ticks),
        renewal_lots,
        entry_lots,
        headroom_lots: cap,
        joint_extra_lots: gross_room.min(i.joint_extra_lots),
        inventory_lots: q,
        eligibility,
        fair,
        risk,
        sides,
    })
}
