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
    /// Conditional mark selection need not be monotone in quantity.
    /// Revalidate the actual signed remainder, not a larger optimal block.
    pub(crate) fn covers(self, original: Self) -> bool {
        match (self, original) {
            (Self::Quote { price, lots }, Self::Quote { price: p, lots: n }) => {
                price == p && n > 0 && n == lots
            }
            (Self::Hold, Self::Hold) | (Self::Withdraw, Self::Withdraw) => true,
            _ => false,
        }
    }
}

#[test]
fn revalidation_never_reprices_or_enlarges_the_signed_order() {
    let order = Side::Quote {
        price: 500,
        lots: 12,
    };
    assert!(order.covers(order));
    assert!(
        !Side::Quote {
            price: 500,
            lots: 13
        }
        .covers(order)
    );
    assert!(
        !Side::Quote {
            price: 500,
            lots: 11
        }
        .covers(order)
    );
    assert!(
        !Side::Quote {
            price: 501,
            lots: 12
        }
        .covers(order)
    );
    assert!(!Side::Hold.covers(order));
    assert!(!Side::Withdraw.covers(Side::Hold));
}

/// Conditional means in the reported timing/rank scenario. Cash and
/// terminal mark are tick-lots. Risk is a preference, not an expense.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ActionAccount {
    #[serde(default)]
    pub paired_floor: [Option<f64>; 9],
    #[serde(default)]
    pub liquidation_spread_cost: f64,
    #[serde(default)]
    pub unsupported_exit_probability: f64,
    #[serde(default)]
    pub effective_windows: f64,
    #[serde(default)]
    pub reached: [bool; 2],
    #[serde(default)]
    pub after_arrival: [bool; 2],
    #[serde(default)]
    pub penetrated: [bool; 2],
    #[serde(default)]
    pub joint: super::lifecycle::JointMoments,
    #[serde(default)]
    pub directional_age_ns: Option<u64>,
    pub centered_cash: f64,
    pub terminal_mark: f64,
    pub risk: f64,
    pub hold_score: f64,
    pub absolute_residual_lots: f64,
    pub inventory_squared_seconds: f64,
    pub fills: [f64; 2],
    pub fill_mid_move: [f64; 2],
    pub open_probability: [f64; 2],
    pub pending_probability: [f64; 2],
    pub late_support: [bool; 2],
    pub commands_first: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub price_ticks: [i64; 2],
    pub size_lots: [i64; 2],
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
    /// Tick-lots over one common finite horizon. Index = bid + 3*ask.
    /// Digits: 0 withdraw/empty, 1 keep, 2 submit/amend.
    /// Relative to holding initial stock through the same window.
    pub action_values: [Option<f64>; 9],
    #[serde(default)]
    pub action_accounts: [Option<ActionAccount>; 9],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Eligibility {
    Ready,
    Pending,
    EntryUnavailable,
    TimingUnavailable,
    DepthUnavailable,
    /// Neither side has independent response evidence. No opening.
    NoResponseEvidence,
    /// No completed public service path or no usable tape of them.
    ServiceUnavailable,
    /// A new opening price inside the external spread has no recorded service.
    InsideSpread,
    /// The queue at this price needs a book aligned with the ticker and prints.
    DepthUnaligned,
    /// Aligned, but the external quantity at this price is not identified.
    OutsideDepth,
    /// Our own display may or may not be part of the public book.
    DisplayUncertain,
    /// No settled rank of the resting order or no valid queue at entry.
    QueueUnidentified,
    /// This side is identified, the opposite order's part is not.
    PeerUnvalued,
    /// The joint evaluation overflowed or was not finite.
    ValuationFailed,
    /// Valued, without a positive improvement over the safe alternative.
    NonpositiveValue,
    NoPriceReach,
    BeforeArrival,
    NoPenetration,
    ScenarioDisagreement,
    RiskLimited,
    QueueLost,
    BelowMinimum,
    RetainPriority,
    CancelBeforeRepost,
}

// Economic changes must survive either ordering of independent commands.
// A risk-mandated withdrawal is never made optional by the score.
#[cfg(test)]
fn select_actions(
    values: [Option<f64>; 9],
    current: [usize; 2],
    base: [usize; 2],
    allow: [[bool; 3]; 2],
    preferred: usize,
) -> [usize; 2] {
    select_paired(None, values, current, base, allow, preferred)
}
fn select_paired(
    accounts: Option<&[Option<ActionAccount>; 9]>,
    values: [Option<f64>; 9],
    current: [usize; 2],
    base: [usize; 2],
    allow: [[bool; 3]; 2],
    preferred: usize,
) -> [usize; 2] {
    let index = |x: [usize; 2]| x[0] + 3 * x[1];
    let Some(reference) = values[index(base)] else {
        return base;
    };
    let improves = |a, b| {
        accounts.is_none_or(|rows| {
            rows[index(a)]
                .and_then(|row| row.paired_floor[index(b)])
                .is_some_and(|v| v > 0.)
        })
    };
    let mut best = base;
    let mut score = reference;
    for k in 0..9 {
        let a = if preferred == 0 {
            [k % 3, k / 3]
        } else {
            [k / 3, k % 3]
        };
        if !(0..2).all(|s| allow[s][a[s]]) {
            continue;
        }
        let Some(v) = values[index(a)] else {
            continue;
        };
        if v <= score || !improves(a, base) {
            continue;
        }
        if (0..2).any(|s| {
            if a[s] != 2 || a[s] == base[s] {
                return false;
            }
            // The peer can still be at its original generation, or its
            // own command may already have taken effect.
            [current, base].into_iter().any(|before| {
                let mut only = before;
                only[s] = 2;
                !improves(only, before)
                    || !values[index(only)]
                        .zip(values[index(before)])
                        .is_some_and(|(x, y)| x > y && x > 0.)
            })
        }) {
            continue;
        }
        best = a;
        score = v;
    }
    best
}

#[test]
fn joint_admission_preserves_liquidation_and_independent_leg_safety() {
    let mut v = [None; 9];
    v[0] = Some(0.);
    v[2] = Some(-1.);
    v[6] = Some(-1.);
    v[8] = Some(4.);
    let allow = [[true, false, true]; 2];
    assert_eq!(select_actions(v, [0, 0], [0, 0], allow, 0), [0, 0]);
    v[2] = Some(1.);
    v[6] = Some(2.);
    assert_eq!(select_actions(v, [0, 0], [0, 0], allow, 0), [2, 2]);
    v[8] = Some(1.);
    assert_eq!(select_actions(v, [0, 0], [0, 0], allow, 0), [0, 2]);
    v[6] = Some(2.);
    v[8] = Some(5.);
    v[2] = Some(-1.);
    // A planned exit has not necessarily taken effect before the bid.
    assert_eq!(
        select_actions(v, [0, 0], [0, 2], [allow[0], [false, false, true]], 0),
        [0, 2]
    );
    v[6] = None;
    assert_eq!(select_actions(v, [0, 0], [0, 2], allow, 0), [0, 2]);
}

// Pre-reserve each feasible minimum. Closing demand beyond that minimum
// also consumes gross resources, but precedes every discretionary increase.
fn allocate(
    free: i64,
    demand: [i64; 2],
    minimum: [i64; 2],
    release: [i64; 2],
    first: usize,
) -> [i64; 2] {
    // When the entire incremental demand fits, projection is the identity.
    if i128::from(demand[0]) + i128::from(demand[1]) <= i128::from(free) {
        return demand;
    }
    let mut left = free;
    let mut amount = [0; 2];
    let mut eligible = demand;
    for s in [first, 1 - first] {
        if minimum[s] > left {
            eligible[s] = 0;
        } else {
            amount[s] = minimum[s];
            left -= minimum[s];
        }
    }
    for s in [first, 1 - first] {
        let close = (release[s].min(eligible[s]) - amount[s]).clamp(0, left);
        amount[s] += close;
        left -= close;
    }
    let extra = [0, 1].map(|s| i128::from(eligible[s] - amount[s]));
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
    demand: [i64; 2],
    minimum: [i64; 2],
    closing: [i64; 2],
    first: usize,
    fits: impl Fn([i64; 2]) -> Result<bool>,
) -> Result<[i64; 2]> {
    project_bounded(demand, minimum, closing, first, |_, _| None, fits)
}

fn project_bounded(
    demand: [i64; 2],
    minimum: [i64; 2],
    closing: [i64; 2],
    first: usize,
    limit: impl Fn([i64; 2], [i64; 2]) -> Option<i64>,
    fits: impl Fn([i64; 2]) -> Result<bool>,
) -> Result<[i64; 2]> {
    if fits(demand)? {
        return Ok(demand);
    }
    // The full request was just rejected on this exact account cut.
    let smaller_fits = |point| -> Result<bool> { Ok(point != demand && fits(point)?) };
    let grow = |base: [i64; 2], end: [i64; 2]| -> Result<[i64; 2]> {
        if base == end || smaller_fits(end)? {
            return Ok(end);
        }
        let delta = [0, 1].map(|s| end[s] - base[s]);
        let span = delta[0].max(delta[1]);
        let point = |step: i64| {
            [0, 1].map(|s| {
                base[s] + (i128::from(delta[s]) * i128::from(step) / i128::from(span)) as i64
            })
        };
        let bound = limit(base, delta).unwrap_or(span);
        if bound == 0 {
            return Ok(base);
        }
        if bound < span {
            let candidate = point(bound);
            if fits(candidate)? {
                return Ok(candidate);
            }
        }
        let (mut lo, mut hi) = (0, bound);
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if fits(point(mid))? {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Ok(point(lo))
    };
    let mut base = [0; 2];
    let mut end = [0; 2];
    for s in [first, 1 - first] {
        if demand[s] == 0 {
            continue;
        }
        let mut block = base;
        block[s] = minimum[s];
        if !smaller_fits(block)? {
            continue;
        }
        base = block;
        end[s] = demand[s];
    }
    // Both legal blocks now own their principal. Only the discretionary
    // remainder can be allocated to closing inventory ahead of new risk.
    let close = [0, 1].map(|s| end[s].min(closing[s]).max(base[s]));
    let released = grow(base, close)?;
    if close == end {
        return Ok(released);
    }
    grow(released, end)
}

#[test]
fn mixed_capital_preserves_release_without_funding_a_flip() {
    // Short 82, a larger bid can flip to long. A mixed book reserves both
    // gross and counterquote principal while a pure unwind only needs 82.
    let reserve = project_capital([80, 80], [10, 10], [80, 0], 0, |[bid, ask]| {
        Ok(bid + ask <= 35)
    })
    .unwrap();
    assert_eq!(reserve, [25, 10]);
    let limit = |budget| {
        project_capital([176, 50], [10, 10], [82, 0], 0, |[bid, ask]| {
            let reserve = if ask == 0 && bid <= 82 {
                82
            } else {
                (82 + bid + ask).max(2 * (82 + ask).max(bid - 82))
            };
            Ok(reserve <= budget)
        })
        .unwrap()
    };
    assert_eq!(limit(82), [82, 0]);
    assert_eq!(limit(184), [84, 10]);
    assert_eq!(limit(308), [176, 50]);
    assert!(
        project_capital([176, 50], [10, 10], [82, 0], 0, |_| Err(
            "missing risk cut".into()
        ))
        .is_err()
    );
}

#[test]
fn shared_capital_preserves_minimums_and_prioritizes_release() {
    let mut prior = [0, 0];
    for free in 0..=180 {
        let funded = allocate(free, [80, 80], [10, 10], [0, 19], 1);
        assert!(funded[0] + funded[1] <= free);
        for s in 0..2 {
            assert!(funded[s] == 0 || (10..=80).contains(&funded[s]));
            // At the exact admission of the second minimum the first
            // gives up discretionary lots. Beyond that both are monotone.
            if free != 20 {
                assert!(funded[s] >= prior[s]);
            }
        }
        prior = funded;
    }
    assert_eq!(allocate(19, [80, 80], [10, 10], [0, 19], 1), [0, 19]);
    assert_eq!(allocate(20, [80, 80], [10, 10], [0, 19], 1), [10, 10]);
    assert_eq!(allocate(29, [80, 80], [10, 10], [0, 19], 1), [10, 19]);
    assert_eq!(allocate(40, [70, 30], [10, 10], [0, 0], 0), [25, 15]);
    assert_eq!(allocate(9, [80, 80], [10, 10], [0, 19], 1), [0, 0]);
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
    assert_eq!(
        sustainable_price(0, fair, entry, renewal, 6004).unwrap(),
        6003
    );
    assert_eq!(
        sustainable_price(1, 12008. - fair, entry, renewal, 6004).unwrap(),
        6005
    );
    assert_eq!(
        sustainable_price(0, fair, renewal, entry, 6004).unwrap(),
        6003
    );
    assert_eq!(sustainable_price(0, 6004.5, 0.5, 0.5, 6004).unwrap(), 6003);
    assert!(sustainable_price(0, fair, entry, f64::NAN, 6004).is_err());
}

pub(super) fn strict_passive(s: usize, boundary: f64, maker: i64) -> Result<i64> {
    if !boundary.is_finite() || boundary.abs() >= (1_u64 << 53) as f64 {
        return Err("quote grid out of range".into());
    }
    Ok(if s == 0 {
        maker.min(boundary.ceil() as i64 - 1)
    } else {
        maker.max(boundary.floor() as i64 + 1)
    })
}

#[test]
fn positive_edge_inside_the_spread_stays_passive() {
    // Book 6010 / 6014. A zero edge at 6012 must round strictly out.
    assert_eq!(strict_passive(0, 6012., 6013).unwrap(), 6011);
    assert_eq!(strict_passive(1, 6012., 6011).unwrap(), 6013);
    assert_eq!(strict_passive(0, 6015.1, 6013).unwrap(), 6013);
    assert_eq!(strict_passive(1, 6008.1, 6011).unwrap(), 6011);
}

#[test]
fn positive_difference_of_minima_does_not_prove_a_paired_improvement() {
    let mut values = [None; 9];
    values[1] = Some(3.);
    values[2] = Some(4.);
    let mut rows = [None; 9];
    let select = |r: &[Option<ActionAccount>; 9]| {
        select_paired(Some(r), values, [1, 0], [1, 0], [[true; 3]; 2], 0)
    };
    assert_eq!(select(&rows), [1, 0]);
    let mut candidate = ActionAccount::default();
    candidate.paired_floor[1] = Some(-10.);
    rows[2] = Some(candidate);
    assert_eq!(select(&rows), [1, 0]);
    candidate.paired_floor[1] = Some(1.);
    rows[2] = Some(candidate);
    assert_eq!(select(&rows), [2, 0]);
}
#[test]
fn replacement_requires_identified_positive_increment_and_funding() {
    let better = |keep, replace| {
        let mut scores = [None; 9];
        scores[1] = keep;
        scores[2] = replace;
        select_actions(scores, [1, 0], [1, 0], [[true; 3]; 2], 0) == [2, 0]
    };
    assert!(!better(None, Some(2.)));
    assert!(!better(Some(2.), None));
    assert!(!better(Some(2.), Some(2.)));
    assert!(!better(Some(-2.), Some(-1.)));
    assert!(better(Some(2.), Some(3.)));
    // Long 154, ask already rests for nine. An optional resize must
    // not be shrunk into an unpriced replacement of those nine lots.
    let funded = |room| {
        project_bounded(
            [12, 154],
            [9, 154],
            [0, 154],
            1,
            |_, _| None,
            |lots| Ok(lots[1] <= room),
        )
        .unwrap()
    };
    assert_eq!(funded(153), [12, 0]);
    assert_eq!(funded(154), [12, 154]);
}

// On a fixed-price order remaining quantity is the only execution
// variable. The filled prefix cancels on both sides of the comparison.
fn entry_limit(
    old_price: Option<i64>,
    price: i64,
    renewal: Option<i64>,
    entry: i64,
) -> Option<i64> {
    if old_price == Some(price) {
        renewal.map(|n| n.min(entry))
    } else {
        Some(entry)
    }
}

#[test]
fn same_price_replacement_after_failed_retention_strictly_reduces() {
    assert_eq!(entry_limit(Some(6043), 6043, None, 36), None);
    let held = 36;
    for renewal in 0..held {
        for proposed in [1, 35, 36, 37, 130] {
            let n = entry_limit(Some(6043), 6043, Some(renewal), proposed).unwrap();
            assert!(n < held && n <= proposed && n <= renewal);
            assert_eq!(
                entry_limit(Some(6043), 6044, Some(renewal), proposed),
                Some(proposed)
            );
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
    signed: Option<([i64; 2], [Option<i64>; 2])>,
    work: Option<&super::inventory::ResourceLimitedWork>,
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
    let before = [
        high.saturating_sub(held[0]),
        low.saturating_neg().saturating_sub(held[1]),
    ];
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
    let mut passive = [
        i.touch.ask_ticks.min(top[1] / tick) - 1,
        i.touch
            .bid_ticks
            .max(top[0] / tick)
            .checked_add(1)
            .ok_or("maker grid overflow")?,
    ];
    let rules = &i.contract.limits;
    if rules.max_price > 0 {
        passive[0] = passive[0].min(rules.max_price / tick);
    }
    let first = 1 + rules.min_price.saturating_sub(1).max(0) / tick;
    passive[1] = passive[1].max(first);
    if let Some(band) = &i.contract.price_band {
        let [lower, upper] = band.quote_bounds(i.official_mark)?;
        let unit = i128::from(tick);
        passive[0] = passive[0].min((upper / unit).min(i128::from(i64::MAX)) as i64);
        passive[1] = passive[1]
            .max(i64::try_from((lower + unit - 1) / unit).map_err(|_| "ask band overflow")?);
    }
    // A blocked side has no executable block to price. Keep its passive
    // bound for the signed cut, never inject it into the peer's valuation.
    let pending =
        [0, 1].map(|s| i.locked[s] || old[s].is_some_and(|o| !o.resting || o.command_pending));
    let priced = [0, 1].map(|s| !pending[s] && risk[s].risk_limit_lots > 0);
    let mut keep = super::risk::keep_risk(&risk);
    let mut prices = passive;
    for s in 0..2 {
        if !priced[s] {
            continue;
        }
        let reference = passive[s]
            .max(1)
            .checked_mul(tick)
            .ok_or("block price overflow")?;
        let m = i.contract.minimum_maker_lots(reference, closing[s])?;
        let cost = super::risk::reservation_cost(&risk, s, before[s], m, &fair);
        risk[s].inventory_width = cost;
        risk[s].half_width = risk[s].required_width() + cost;
        keep[s].inventory_width = cost;
        keep[s].half_width = keep[s].required_width() + cost;
        prices[s] = sustainable_price(
            s,
            fair.price,
            risk[s].half_width,
            keep[s].half_width,
            passive[s],
        )?;
    }
    if let Some(o) = old[1] {
        prices[0] = prices[0].min(o.price_ticks - 1);
    }
    if let Some(o) = old[0] {
        prices[1] = prices[1].max(o.price_ticks.checked_add(1).ok_or("price overflow")?);
    }
    if let Some((limit, _)) = signed {
        prices[0] = prices[0].min(limit[0]);
        prices[1] = prices[1].max(limit[1]);
    }
    if crossed_targets(priced, prices) {
        return Err("crossed passive quotes".into());
    }
    let resting_room = keep.each_ref().map(|r| r.risk_limit_lots);
    let mut renewal_lots = [None; 2];
    let mut entry_lots = [None; 2];
    for s in 0..2 {
        let Some(o) = old[s] else { continue };
        if !priced[s] {
            continue;
        }
        let Some(price) = o.price_ticks.checked_mul(tick) else {
            continue;
        };
        if !i.depth.permits(s, price, top) {
            continue;
        }
        renewal_lots[s] = Some(
            super::risk::renewal_capacity(&keep, s, before[s], o.price_ticks, held[s], &fair)
                .min(resting_room[s]),
        );
    }
    let can_keep =
        [0, 1].map(|s| held[s] > 0 && renewal_lots[s].is_some_and(|limit| held[s] <= limit));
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
                Eligibility::NoResponseEvidence
            } else {
                Eligibility::RiskLimited
            };
            continue;
        }
        // GTX reduce-only cannot change purpose through Modify. Keep the
        // original when safe, otherwise cancel before re-evaluating the slot.
        if let Some(o) = old[s] {
            let original = o
                .filled_lots
                .checked_add(o.remaining_lots)
                .ok_or("order total overflow")?;
            let price = o
                .price_ticks
                .checked_mul(tick)
                .ok_or("order price overflow")?;
            if rules.below_notional(
                price,
                original.checked_mul(lot).ok_or("order size overflow")?,
            ) {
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
        resize[s] = can_keep[s]
            && held[s] < closing[s]
            && i.contract.capabilities.amend_loses_priority
            && old[s].is_some_and(|o| o.price_ticks == prices[s]);
        // Entry requires a separate operation clock. Unsafe resting orders
        // are withdrawn in the common retention pass below.
        if !risk[s].entry_supported {
            eligibility[s] = if can_keep[s] {
                Eligibility::RetainPriority
            } else if fair.entry_clock_supported[s] {
                Eligibility::RiskLimited
            } else {
                Eligibility::TimingUnavailable
            };
            continue;
        }
        if !i.entry[s] {
            eligibility[s] = Eligibility::EntryUnavailable;
            continue;
        }
        let price = prices[s].checked_mul(tick).ok_or("price overflow")?;
        if price <= 0 || price < rules.min_price || (rules.max_price > 0 && price > rules.max_price)
        {
            eligibility[s] = Eligibility::EntryUnavailable;
            continue;
        }
        if !i.depth.permits(s, price, top) {
            eligibility[s] = Eligibility::DepthUnavailable;
            continue;
        }
        let venue = (rules.max_quantity / lot)
            .saturating_sub(old[s].map_or(0, |o| o.filled_lots))
            .max(0);
        let limit = signed
            .and_then(|(_, blocks)| blocks[s])
            .map_or(venue, |n| n.min(venue));
        let Ok(minimum) = i.contract.minimum_maker_lots(price, closing[s]) else {
            eligibility[s] = Eligibility::EntryUnavailable;
            continue;
        };
        if old[s].is_some()
            && rules.below_notional(price, minimum.checked_mul(lot).ok_or("minimum overflow")?)
        {
            eligibility[s] = if can_keep[s] {
                Eligibility::RetainPriority
            } else {
                Eligibility::CancelBeforeRepost
            };
            if !can_keep[s] {
                sides[s] = Side::Withdraw;
                size[s] = 0;
            }
            continue;
        }
        minimum_lots[s] = Some(minimum);
        let economic_cap = super::risk::priced_lots(&risk, s, before[s], prices[s], minimum, &fair);
        // Entry already includes cancellation risk and the same inventory cost.
        entry_lots[s] = Some(economic_cap);
        if resize[s] {
            let n = economic_cap.min(limit).min(closing[s]);
            if n > held[s] && n >= minimum {
                let renewed =
                    super::risk::renewal_capacity(&keep, s, before[s], prices[s], n, &fair);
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
            old[s].map(|o| o.price_ticks),
            prices[s],
            renewal_lots[s],
            limit.min(economic_cap),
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
    use super::passage::{exit::Policy, paired};
    let exit_size = |_side: usize, price: i64, reduce: i64| {
        let atoms = price.checked_mul(tick)?;
        if atoms <= 0 || atoms < rules.min_price || (rules.max_price > 0 && atoms > rules.max_price)
        {
            return None;
        }
        if let Some(band) = &i.contract.price_band {
            let [lo, hi] = band.quote_bounds(i.official_mark).ok()?;
            if !(lo..=hi).contains(&i128::from(atoms)) {
                return None;
            }
        }
        let n = reduce
            .min(rules.max_quantity / lot)
            .min(i64::from(c.maximum_gross_lots));
        (n >= i.contract.minimum_maker_lots(atoms, reduce).ok()?).then_some(n)
    };
    let service_tape = || {
        let law = clock.paths?;
        let current = super::model::Book {
            best: [i.touch.bid_ticks, i.touch.ask_ticks],
            shown: i.touch.depth_lots,
        };
        if !current.valid()
            || !law.cuts.iter().any(|cut| {
                cut.book.spread() == current.spread()
                    && law.window(*cut, fair.inventory_horizon_ns).is_some()
            })
        {
            return None;
        }
        let policy = Policy {
            switch_ns: fair.horizon_ns,
            end_ns: fair.inventory_horizon_ns,
            post_ns: clock.post_ns.filter(|_| i.request_headroom > 0),
            cancel_ns: clock.cancel_ns.filter(|_| i.cancel_allowed),
            report_ns: clock.post_ns.unwrap_or(fair.inventory_horizon_ns),
            rates: [0, 1].map(|s| risk[s].inventory_cost_rate),
            current,
            size: &exit_size,
            commands_first: false,
            bucket_end: false,
            through: true,
        };
        Some(paired::Tape {
            law,
            policy,
            work,
            context: Some((i.now_ns, i.spell)),
        })
    };
    let resting = [0, 1].map(|s| {
        let o = old[s]?;
        Some(if fair.partial_depth {
            Err(Eligibility::DisplayUncertain)
        } else {
            match super::risk::distance(i, s, o.price_ticks) {
                None => paired::Leg::unserved(held[s]).ok_or(Eligibility::ValuationFailed),
                Some(d) if !super::risk::ranked(i, s, d) => Err(Eligibility::DepthUnaligned),
                Some(_) => paired::Leg::resting(o, held[s])
                    .and_then(|mut leg| {
                        if o.unsettled_rank() {
                            leg.pending_rank(o.same_level_ahead_lots?)?;
                        }
                        Some(leg)
                    })
                    .ok_or(Eligibility::QueueUnidentified),
            }
        })
    });
    // Reuse the exact table for a subset of already compared actions.
    // Never reuse it after repricing or changing the signed remainder.
    let evaluated = std::cell::Cell::new(None::<([Side; 2], ScoreTable)>);
    let planned = |s: usize, price: i64, lots: i64| {
        if fair.partial_depth {
            return Err(Eligibility::DisplayUncertain);
        }
        let d = super::risk::distance(i, s, price).ok_or(Eligibility::InsideSpread)?;
        let row = fair.ladder.get(d);
        // A leading ticker identifies the touch quantity alone.
        let external = if let Some(n) = row.and_then(|r| r.external_depth[s]) {
            n
        } else if !i.depth.book_matches() && d == 0 {
            // The fitted response ladder can be shorter than price support.
            // Partial/ambiguous own display is rejected above.
            i.depth
                .fresh_post(s, d, i.touch.depth_lots[s], !fair.partial_depth)
                .ok_or(Eligibility::DepthUnaligned)?
        } else {
            let level = i.funding.external_lots(i.depth, s, price)?;
            if row.is_some() {
                return Err(Eligibility::DisplayUncertain);
            }
            level
        };
        paired::Leg::planned(clock.delays[s], external, price, lots)
            .ok_or(Eligibility::QueueUnidentified)
    };
    let score_orders = |actions: [Side; 2]| -> std::result::Result<ScoreTable, [Eligibility; 2]> {
        if let Some((evaluated_actions, mut table)) = evaluated.get()
            && (0..2).all(|s| {
                !matches!(actions[s], Side::Quote { .. }) || actions[s] == evaluated_actions[s]
            })
        {
            for (id, x) in table.values.iter_mut().enumerate() {
                if (id % 3 == 2 && !matches!(actions[0], Side::Quote { .. }))
                    || (id / 3 == 2 && !matches!(actions[1], Side::Quote { .. }))
                {
                    *x = None;
                    table.accounts[id] = None;
                }
            }
            return Ok(table);
        }
        // An unidentified existing order leaves no reference action.
        let fault = [0, 1].map(|s| {
            if pending[s] {
                return Some(Eligibility::Pending);
            }
            resting[s].as_ref()?.as_ref().err().copied()
        });
        if fault != [None; 2] {
            return Err(fault.map(|f| f.unwrap_or(Eligibility::PeerUnvalued)));
        }
        let tape = service_tape().ok_or([Eligibility::ServiceUnavailable; 2])?;
        let mut unvalued = [None; 2];
        let choices = [0, 1].map(|s| {
            let new = match actions[s] {
                Side::Quote { price, lots } => match planned(s, price, lots) {
                    // The reference action itself. Its own fills are common
                    // to every comparison of the peer.
                    Err(Eligibility::InsideSpread) if closes(lots, closing[s], can_keep[s]) => {
                        paired::Leg::unserved(lots)
                    }
                    leg => leg.map_err(|e| unvalued[s] = Some(e)).ok(),
                },
                _ => None,
            };
            paired::Choices {
                new,
                old: resting[s].as_ref().and_then(|r| r.as_ref().ok()).cloned(),
                cancel_ns: clock.cancel_ns,
            }
        });
        let (values, mut accounts) =
            paired::evaluate(&tape, choices, q).ok_or([Eligibility::ValuationFailed; 2])?;
        for account in accounts.iter_mut().flatten() {
            account.directional_age_ns = i.directional_age_ns;
        }
        let table = ScoreTable {
            values,
            accounts,
            unvalued,
        };
        evaluated.set(Some((actions, table)));
        Ok(table)
    };
    let preferred = if q != 0 {
        usize::from(q > 0)
    } else if !priced[0] || !priced[1] {
        usize::from(priced[1])
    } else if add.contains(&0) {
        usize::from(add[0] == 0)
    } else {
        let scores = score_orders([0, 1].map(|s| Side::Quote {
            price: prices[s],
            lots: minimum[s] + held[s],
        }));
        usize::from(scores.is_ok_and(|ScoreTable { values: v, .. }| {
            v[6 + usize::from(can_keep[0])] > v[2 + 3 * usize::from(can_keep[1])]
        }))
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
        sides[s] = if size[s] <= 0 || size[s] < min {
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
    if demand != [0, 0] {
        let floor = [0, 1].map(|s| {
            if demand[s] == 0 {
                0
            } else {
                minimum_lots[s].expect("quoted minimum")
            }
        });
        let funded = project_bounded(
            demand,
            floor,
            closing,
            preferred,
            |base, delta| i.funding.ray_limit(prices, base, delta),
            i.funding.capacity(
                i.now_ns,
                i.next_order_id,
                prices,
                old.map(|o| o.map(|o| o.order_id)),
            )?,
        )?;
        for s in 0..2 {
            if funded[s] == demand[s] {
                continue;
            }
            if can_keep[s] && funded[s] <= held[s] {
                eligibility[s] = Eligibility::RetainPriority;
                sides[s] = Side::Hold;
                size[s] = held[s];
            } else if funded[s] == 0 {
                eligibility[s] = Eligibility::RiskLimited;
                sides[s] = Side::Withdraw;
                size[s] = 0;
            } else {
                sides[s] = Side::Quote {
                    price: prices[s],
                    lots: funded[s],
                };
                size[s] = funded[s];
            }
        }
    }
    // One funded proposal per side. A failed price does not authorize
    // a search for another level or another signed quantity.
    for s in 0..2 {
        // Normalize after funding, before Desired and the command
        // generation are derived. The filled prefix cancels in the diff.
        if let (Some(o), Side::Quote { price, lots }) = (old[s], sides[s])
            && price == o.price_ticks
            && lots == held[s]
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
    }
    // A projection only shrinks a quote or moves it to Hold/Withdraw.
    // A retained order can only be withdrawn. Recheck the peer whenever
    // its proposed reverse quantity changes, without an iteration cutoff.
    let mut action_values = [None; 9];
    let mut action_accounts = [None; 9];
    // An order inside the spread has no value to compare its withdrawal with.
    let withdrawable = [0, 1].map(|s| {
        i.cancel_allowed
            && old[s].is_none_or(|o| super::risk::distance(i, s, o.price_ticks).is_some())
    });
    let final_limits = loop {
        // Both legs see the same immutable pre-projection actions. If a
        // peer disappears, recompute the surviving limit from the original
        // size, never from a provisional reduction at a discarded level.
        let original = sides;
        let limit_for = |s: usize, peer: Side| {
            let r = 1 - s;
            let base = if eligibility[s] == Eligibility::RetainPriority {
                resting_room[s]
            } else {
                risk[s].risk_limit_lots
            };
            if size[s] == 0
                || eligibility[s] == Eligibility::Pending
                || matches!(peer, Side::Hold)
                || (peer == Side::Withdraw
                    && (old[r].is_none() || eligibility[r] == Eligibility::QueueLost))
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
            super::risk::peer_limit(i, &fair, &clock, terms, s, held[s], price, minimum, peer)
                .min(base)
        };
        let mut limits = [0, 1].map(|s| limit_for(s, original[1 - s]));
        let blocked = [0, 1].map(|s| match original[s] {
            Side::Quote { .. } => minimum_lots[s].is_none_or(|m| limits[s] < m),
            Side::Hold => eligibility[s] == Eligibility::RetainPriority && limits[s] < held[s],
            Side::Withdraw => false,
        });
        if blocked.contains(&true) {
            let removed = if blocked[1 - preferred] {
                1 - preferred
            } else {
                preferred
            };
            let survivor = 1 - removed;
            if original[removed] != Side::Withdraw {
                limits[survivor] = limit_for(survivor, Side::Withdraw);
            }
        }
        for s in 0..2 {
            if eligibility[s] == Eligibility::Pending {
                continue;
            }
            if size[s] <= limits[s] {
                continue;
            }
            if resize[s] && held[s] <= limits[s] {
                size[s] = held[s];
                sides[s] = Side::Hold;
                eligibility[s] = Eligibility::RetainPriority;
            } else if let Side::Quote { price, .. } = original[s]
                && minimum_lots[s].is_some_and(|min| limits[s] >= min)
            {
                size[s] = limits[s];
                sides[s] = Side::Quote {
                    price,
                    lots: size[s],
                };
            } else {
                sides[s] = Side::Withdraw;
                size[s] = 0;
                eligibility[s] = Eligibility::RiskLimited;
            }
        }
        if sides != original {
            continue;
        }
        let (base, allow) = action_set(sides, held, closing, can_keep, withdrawable);
        if !sides.iter().any(|side| matches!(side, Side::Quote { .. }))
            && !allow.iter().any(|row| row[0] && row[1])
        {
            break limits;
        }
        let table = score_orders(sides);
        let scores = table.map_or([None; 9], |t| t.values);
        action_values = scores;
        action_accounts = table.map_or([None; 9], |t| t.accounts);
        let best = select_paired(
            Some(&action_accounts),
            scores,
            held.map(|n| usize::from(n > 0)),
            base,
            allow,
            preferred,
        );
        for s in 0..2 {
            if pending[s] || sides[s] == Side::Withdraw {
                continue;
            }
            if best[s] == 1 {
                sides[s] = Side::Hold;
                size[s] = held[s];
                eligibility[s] = Eligibility::RetainPriority;
            } else if best[s] == 0 && (held[s] > 0 || matches!(sides[s], Side::Quote { .. })) {
                eligibility[s] = refusal(&table, s, base, matches!(sides[s], Side::Quote { .. }));
                sides[s] = Side::Withdraw;
                size[s] = 0;
            }
        }
        if sides == original {
            break limits;
        }
    };
    for s in 0..2 {
        if eligibility[s] != Eligibility::Pending {
            risk[s].risk_limit_lots = final_limits[s];
        }
    }
    for s in 0..2 {
        if eligibility[s] == Eligibility::RetainPriority {
            let risk_limit_lots = risk[s].risk_limit_lots;
            risk[s] = keep[s].clone();
            risk[s].risk_limit_lots = risk_limit_lots;
        }
    }
    Ok(Target {
        deferred: [None, None],
        action_values,
        action_accounts,
        price_ticks: prices,
        size_lots: size,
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

#[derive(Clone, Copy)]
struct ScoreTable {
    accounts: [Option<ActionAccount>; 9],
    values: super::passage::paired::Scores,
    /// Why a proposed quote of each side has no value.
    unvalued: [Option<Eligibility>; 2],
}

// The one reason a side was withdrawn by the comparison, own cause first.
fn refusal(
    table: &std::result::Result<ScoreTable, [Eligibility; 2]>,
    s: usize,
    base: [usize; 2],
    quoted: bool,
) -> Eligibility {
    let ScoreTable {
        values, unvalued, ..
    } = match table {
        Ok(table) => table,
        Err(fault) => return fault[s],
    };
    if let Some(cause) = unvalued[s].filter(|_| quoted) {
        return cause;
    }
    let mut action = base;
    if quoted {
        action[s] = 2;
    }
    if [base, action]
        .iter()
        .all(|a| values[a[0] + 3 * a[1]].is_some())
    {
        let id = action[0] + 3 * action[1];
        if let Ok(t) = table
            && let Some(a) = t.accounts[id]
        {
            if quoted && base == [0, 0] && !a.penetrated[s] {
                return if !a.reached[s] {
                    Eligibility::NoPriceReach
                } else if !a.after_arrival[s] {
                    Eligibility::BeforeArrival
                } else {
                    Eligibility::NoPenetration
                };
            }
            if values[id] > values[base[0] + 3 * base[1]] {
                return Eligibility::ScenarioDisagreement;
            }
        }
        Eligibility::NonpositiveValue
    } else if unvalued[1 - s].is_some() {
        Eligibility::PeerUnvalued
    } else {
        // The remaining gap is a withdrawal without a cancellation clock.
        Eligibility::TimingUnavailable
    }
}

#[test]
fn each_refusal_names_one_cause_on_the_side_that_has_it() {
    let mut table = ScoreTable {
        values: [None; 9],
        accounts: [None; 9],
        unvalued: [Some(Eligibility::InsideSpread), None],
    };
    table.values[0] = Some(0.);
    table.values[6] = Some(1.);
    // An inside bid leaves the ask valued and selectable.
    let allow = [[true, false, true]; 2];
    assert_eq!(
        select_actions(table.values, [0; 2], [0; 2], allow, 0),
        [0, 2]
    );
    assert_eq!(
        refusal(&Ok(table), 0, [0; 2], true),
        Eligibility::InsideSpread
    );
    assert_eq!(
        refusal(&Ok(table), 1, [0; 2], true),
        Eligibility::NonpositiveValue
    );
    assert_eq!(
        refusal(&Ok(table), 1, [2, 0], true),
        Eligibility::PeerUnvalued
    );
    let fault = [Eligibility::QueueUnidentified, Eligibility::PeerUnvalued];
    assert_eq!([0, 1].map(|s| refusal(&Err(fault), s, [0; 2], true)), fault);
    table.unvalued = [None; 2];
    assert_eq!(
        refusal(&Ok(table), 0, [1, 0], false),
        Eligibility::TimingUnavailable
    );
}

// A reducing quote that replaces nothing worth keeping needs no score.
fn closes(lots: i64, closing: i64, can_keep: bool) -> bool {
    !can_keep && lots <= closing
}

fn action_set(
    sides: [Side; 2],
    held: [i64; 2],
    closing: [i64; 2],
    can_keep: [bool; 2],
    withdrawable: [bool; 2],
) -> ([usize; 2], [[bool; 3]; 2]) {
    let base = [0, 1].map(|s| match sides[s] {
        Side::Hold if held[s] > 0 => 1,
        Side::Quote { .. } if can_keep[s] => 1,
        Side::Quote { lots, .. } if closes(lots, closing[s], can_keep[s]) => 2,
        _ => 0,
    });
    let allow = [0, 1].map(|s| {
        [
            base[s] == 0 || (base[s] == 1 && held[s] > closing[s] && withdrawable[s]),
            base[s] == 1,
            matches!(sides[s], Side::Quote { .. }),
        ]
    });
    (base, allow)
}
