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
    pub headroom_lots: [i64; 2],
    pub joint_extra_lots: i64,
    pub inventory_lots: i64,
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

fn priority(
    clock: &super::fair::ServiceClock<'_>,
    i: &ControlInputs<'_>,
    f: &Fair,
    s: usize,
    price: i64,
    o: &super::execution::OrderBelief,
) -> Option<Priority> {
    if !i.contract.capabilities.amend_loses_priority {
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

// Pre-reserve each feasible minimum. Closing demand beyond that minimum
// also consumes gross resources, but precedes every discretionary increase.
fn allocate(free: i64, demand: [i64;2], minimum: [i64;2], release: [i64;2], first: usize) -> [i64;2] {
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
// lot pairs. Keep the closing segment ahead of every exposure increase.
// For fixed active legs, grow both discretionary tails on one integer ray.
fn project_capital(
    demand: [i64; 2], minimum: [i64; 2], closing: [i64; 2], first: usize,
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
        let (mut lo, mut hi) = (0, span);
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
        let mut close = block;
        close[s] = demand[s].min(closing[s]).max(minimum[s]);
        base = grow(block, close)?;
        end[s] = demand[s];
    }
    grow(base, end)
}

#[test]
fn mixed_capital_preserves_release_without_funding_a_flip() {
    // Short 82, a larger bid can flip to long. A mixed book reserves both
    // gross and counterquote principal while a pure unwind only needs 82.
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

fn strict_passive(s: usize, boundary: f64, maker: i64) -> Result<i64> {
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
    let (center, mut risk) = super::risk::assess(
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
    let mut prices = passive;
    for s in 0..2 {
        let sign = [1., -1.][s];
        let reference = passive[s].max(1).checked_mul(tick).ok_or("block price overflow")?;
        let m = i.contract.minimum_post_lots(reference)?;
        let cost = super::risk::block_cost(&risk, s, before[s], m, &fair) / m as f64;
        let row = &mut risk[s];
        row.inventory_width = cost - sign * (fair.price - center);
        row.half_width = row.market_width + row.inventory_width + row.selection.premium_ticks;
        let boundary = fair.price - sign * (row.market_width + row.selection.premium_ticks + cost);
        prices[s] = strict_passive(s, boundary, passive[s])?;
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
    if prices[0] >= prices[1] {
        return Err("crossed passive quotes".into());
    }
    let keep = if old.iter().any(Option::is_some) {
        super::risk::keep_risk(i, &fair, &risk)
    } else { risk };
    let closing = before.map(|x| x.saturating_neg().max(0));
    let can_keep = [0usize, 1].map(|s| {
        let Some(o) = old[s] else { return false };
        let safe = held[s] <= super::risk::priced_lots(&keep, s, before[s], o.price_ticks, 1, &fair);
        let covered = o
            .price_ticks
            .checked_mul(tick)
            .is_some_and(|p| i.depth.permits(s, p, top));
        // Remainders already own a slot. Require actual price coverage,
        // but never an exact posterior or a new-order minimum for renewal.
        safe && covered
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
        // The other slot's vacancy says nothing about this order's
        // priority. Evaluate improvements against the measured queue.
        if can_keep[s] && old[s].is_some_and(|o| if s == 0 {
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
        let anchored = old[s].is_none() && price == top[s] && i.depth.post_anchor(s).is_some();
        if !anchored && !i.depth.permits(s, price, top) {
            eligibility[s] = Eligibility::DepthUnavailable;
            continue;
        }
        let limit = (rules.max_quantity / lot)
            .saturating_sub(old[s].map_or(0, |o| o.filled_lots))
            .max(0);
        let Ok(minimum) = i.contract.minimum_post_lots(price) else {
            eligibility[s] = Eligibility::EntryUnavailable;
            continue;
        };
        minimum_lots[s] = Some(minimum);
        let economic_cap = super::risk::priced_lots(&risk, s, before[s], prices[s], minimum, &fair);
        let maximum = limit.min(economic_cap);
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
    let preferred = if q != 0 { usize::from(q > 0) } else {
        let value = [0, 1].map(|s| super::risk::edge(&risk, s, before[s], prices[s], minimum[s] + held[s], &fair));
        usize::from(value[1] > value[0] || (value[1] == value[0] && i.next_order_id % 2 == 1))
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
    let demand = sides.map(|side| match side {
        Side::Quote { lots, .. } => lots,
        _ => 0,
    });
    if demand != [0,0] {
        let floor = [0,1].map(|s| if demand[s] == 0 { 0 }
            else { minimum_lots[s].expect("quoted minimum") });
        let funded = project_capital(demand, floor, closing, preferred,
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
        let minimum = match original[s] {
            Side::Quote { .. } => minimum_lots[s].expect("quoted minimum"),
            _ => 1,
        };
        super::risk::peer_limit(i, &fair, &clock, terms, s, held[s], price, minimum, peer)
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
    Ok(Target {
        deferred: [None, None],
        priority: priority_checks,
        price_ticks: prices,
        size_lots: size,
        headroom_lots: cap,
        joint_extra_lots: gross_room.min(i.joint_extra_lots),
        inventory_lots: q,
        eligibility,
        observed_holding_seconds: i.holding_by_side,
        fair,
        risk,
        center,
        sides,
    })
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
    /// Exposure budget in seconds. Completed episodes identify the
    /// conditional remaining duration. A still-open episode contributes
    /// its measured age as a floor, never as a completed duration.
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
        let elapsed = age as f64 * 1e-9;
        if weight > 0. {
            Some((total / weight * 1e-9).max(elapsed))
        } else {
            (age > 0).then_some(elapsed)
        }
    }
}

#[test]
fn live_holding_floor_does_not_complete_a_censored_episode() {
    let mut h = Holding::default();
    assert_eq!(h.seconds(-1, -3, 7), None);
    h.record(0, -3, 1);
    h.record(-3, -2, 1_000_000_001);
    assert_eq!(h.seconds(-1, -2, 2_000_000_001), Some(2.));
    assert_eq!(h.seconds(1, -2, 2_000_000_001), None);
    h.record(-2, 0, 3_000_000_001);
    assert_eq!(h.seconds(-1, 0, 3_000_000_001), Some(3.));
}
