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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub price_ticks: [i64; 2],
    pub size_lots: [i64; 2],
    pub headroom_lots: [i64; 2],
    /// Exposure before replacing this side, excluding its own prior generation.
    pub other_exposure_lots: [i64; 2],
    pub external_depth_lots: [Option<i64>; 2],
    pub check_planned: [bool; 2],
    pub previous_ticks: [Option<i64>; 2],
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
    EntryUnavailable,
    TimingUnavailable,
    DepthUnavailable,
    ServiceUnavailable,
    ReverseLimited,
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

// Compare time to the first lot at the two actual levels. A less passive
// resting price, missing queue, or oversized obligation cannot qualify.
fn priority(
    i: &ControlInputs<'_>,
    f: &Fair,
    s: usize,
    price: i64,
    o: &super::execution::OrderBelief,
    top: [i64; 2],
    factor: f64,
) -> Option<Priority> {
    if !i.contract.capabilities.amend_loses_priority
        || (if s == 0 {
            o.price_ticks >= price
        } else {
            o.price_ticks <= price
        })
        || !i
            .depth
            .permits(s, o.price_ticks.checked_mul(i.tick_atoms)?, top)
    {
        return None;
    }
    let level = |p| f.ladder.get(super::risk::distance(i, s, p)?);
    let old = level(o.price_ticks)?;
    let new = level(price)?;
    let flow = old.public_service[s]?;
    let replacement = new.service[s]?;
    if flow <= 0.
        || replacement <= 0.
        || o.remaining_lots as f64 > (flow.min(old.public_depth[s]?) * factor).floor()
    {
        return None;
    }
    let lag = f.side_lag_ns[s] as f64 * 1e-9;
    let cycle = f.entry_ns[s] as f64 * 1e-9;
    let keep_seconds =
        (o.queue_ahead_lots.as_ref()?.upper + 1.) * (f.service_ns as f64 * 1e-9) / flow;
    let replace_seconds = lag + (new.projected_depth[s]? + 1.) * cycle / replacement;
    (keep_seconds.is_finite() && replace_seconds.is_finite()).then_some(Priority {
        measured_wait_ratios: i.feedback.wait_ratios(s, f),
        keep_seconds,
        replace_seconds,
    })
}

pub(crate) fn target(i: &ControlInputs<'_>, c: &LocalContinuation, fair: Fair) -> Result<Target> {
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
    if !i.orders.iter().any(|o| o.remaining_lots > 0)
        && fair
            .ladder
            .iter()
            .all(|row| row.service.iter().all(Option::is_none))
    {
        return Err("Unknown: no ordinary print attribution".into());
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
    let held = old.map(|o| o.map_or(0, |o| o.remaining_lots));
    let (center, mut risk) =
        super::risk::assess(i, c, &fair, old, [hi, lo.saturating_neg()], cash, wealth)?;
    // Round each reservation boundary separately. Preserve the external
    // spread even if the two independent roundings land on adjacent ticks.
    let bid = (center - risk[0].half_width).round();
    let ask = (center + risk[1].half_width).round();
    if !(bid >= 1. && ask > bid && ask < (1_u64 << 53) as f64) {
        return Err("quote grid out of range".into());
    }
    let mut prices = [
        (bid as i64).min((top[1] - 1) / tick),
        (ask as i64).max(top[0] / tick + 1),
    ];
    if let Some(o) = old[1] {
        prices[0] = prices[0].min(o.price_ticks - 1);
    }
    if let Some(o) = old[0] {
        prices[1] = prices[1].max(o.price_ticks.checked_add(1).ok_or("price overflow")?);
    }
    let keep = super::risk::keep_risk(i, &fair, &risk)?;
    let can_keep = |s: usize, limit: i64| {
        let Some(o) = old[s] else { return false };
        let boundary = (center - [1., -1.][s] * keep[s].0).round();
        let safe = (o.price_ticks as f64 - boundary) * [1., -1.][s] <= 0.;
        let covered = o
            .price_ticks
            .checked_mul(tick)
            .is_some_and(|p| i.depth.permits(s, p, top));
        let supported = super::risk::distance(i, s, o.price_ticks)
            .and_then(|d| fair.ladder.get(d)?.public_service[s].zip(i.external_ladder.get(d)?[s]))
            .is_some_and(|(flow, depth)| {
                held[s] as f64 <= (flow.min(depth as f64) * keep[s].1 * [1. - x, 1. + x][s]).floor()
            });
        safe && covered && supported && held[s] <= limit
    };
    let mut priority_checks = [None; 2];
    let mut size = held;
    let mut sides = [Side::Hold; 2];
    let mut eligibility = [Eligibility::Ready; 2];
    for s in 0..2 {
        if i.locked[s]
            || old[s].is_some_and(|o| !o.resting || o.command_pending || o.awaiting_rank())
        {
            eligibility[s] = Eligibility::Pending;
            continue;
        }
        let reverse = 1 - s;
        risk[s].exit_limit_lots = risk[s].exit_limit_lots.min(super::risk::planned_limit(
            i,
            c,
            &fair,
            s,
            held[s],
            prices[reverse],
            old[reverse],
        ));
        if risk[s].exit_limit_lots == 0 {
            size[s] = 0;
            sides[s] = Side::Withdraw;
            eligibility[s] = Eligibility::ReverseLimited;
            continue;
        }
        if old[s].is_some_and(|o| o.price_ticks == prices[s])
            && can_keep(s, risk[s].exit_limit_lots)
        {
            eligibility[s] = Eligibility::RetainPriority;
            continue;
        }
        if !fair.measured_entry[s] {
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
        let distance = if s == 0 {
            i.touch.bid_ticks - prices[s]
        } else {
            prices[s] - i.touch.ask_ticks
        };
        let Some(row) = usize::try_from(distance)
            .ok()
            .and_then(|d| fair.ladder.get(d))
        else {
            eligibility[s] = Eligibility::DepthUnavailable;
            continue;
        };
        let Some((service, projected_depth)) = row.service[s].zip(row.projected_depth[s]) else {
            eligibility[s] = Eligibility::ServiceUnavailable;
            continue;
        };
        let base = service.min(projected_depth) * risk[s].size_factor;
        size[s] = ((base * [1. - x, 1. + x][s]).floor() as i64)
            .clamp(0, limit.min(risk[s].exit_limit_lots));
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
            && !can_keep(s, risk[s].exit_limit_lots)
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
    let add = [0, 1].map(|s| (size[s] - held[s]).max(0));
    let total = i128::from(add[0]) + i128::from(add[1]);
    for s in 0..2 {
        if eligibility[s] != Eligibility::Ready {
            continue;
        }
        if total > i128::from(free) && add[s] > 0 {
            size[s] = held[s] + (i128::from(add[s]) * i128::from(free) / total) as i64;
        }
        let price = prices[s];
        let min = i.contract.minimum_post_lots(price * tick)?;
        if fair.startup && old[s].is_none() {
            size[s] = size[s].min(min);
        }
        if held[s] <= size[s] && size[s] >= min && can_keep(s, risk[s].exit_limit_lots) {
            priority_checks[s] = old[s].and_then(|o| {
                priority(
                    i,
                    &fair,
                    s,
                    price,
                    o,
                    top,
                    risk[s].size_factor * [1. - x, 1. + x][s],
                )
            });
        }
        sides[s] = if priority_checks[s].is_some_and(|p| match p.measured_wait_ratios {
            Some([a, b]) => {
                p.keep_seconds.min(fair.horizon_ns as f64 * 1e-9) * a
                    <= p.replace_seconds.min(fair.horizon_ns as f64 * 1e-9) * b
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
    Ok(Target {
        deferred: [None, None],
        priority: priority_checks,
        price_ticks: prices,
        size_lots: size,
        headroom_lots: cap,
        external_depth_lots: [0, 1].map(|s| {
            super::risk::distance(i, s, prices[s])
                .and_then(|d| i.external_ladder.get(d))
                .and_then(|row| row[s])
        }),
        previous_ticks: [0, 1].map(|s| {
            old[s]
                .filter(|o| !i.locked[s] && o.resting && !o.command_pending && !o.awaiting_rank())
                .map(|o| o.price_ticks)
        }),
        check_planned: [0, 1].map(|s| matches!(sides[s], Side::Quote { .. })),
        other_exposure_lots: [
            high.saturating_sub(held[0]),
            low.saturating_neg().saturating_sub(held[1]),
        ],
        joint_extra_lots: free,
        inventory_lots: q,
        inventory_fraction: x,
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
    elapsed: [u128; 2],
    completed: [u64; 2],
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
            self.elapsed[s] = self.elapsed[s].saturating_add(u128::from(dt));
            self.completed[s] = self.completed[s].saturating_add(1);
        }
        self.opened = (after != 0).then_some(now);
    }
    pub(crate) fn seconds(&self, q: i64) -> Option<f64> {
        let s = usize::from(q > 0);
        (q != 0 && self.completed[s] > 0)
            .then(|| self.elapsed[s] as f64 * 1e-9 / self.completed[s] as f64)
    }
}
