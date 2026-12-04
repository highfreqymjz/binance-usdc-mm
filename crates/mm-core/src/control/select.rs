//! Legal reference actions, inventory-policy rows and published-action
//! execution. Hard protection, authorization and venue
//! legality are revalidated by the Core before anything is sent.
use super::execution::OrderBelief;
use super::fill::{FillMoments, Life};
use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_items, reserve_solver_buffers, solver_resource_exhausted};
use super::kernel::{self, KernelInput};
use super::market::Touch;
use super::model::{CommandOperation, Model};
use super::fill::PostRejectionBound;
use super::snapshot::LocalContinuation;
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};
use serde::{Deserialize, Serialize};

/// Everything the controller reads at a cut, assembled by the Core from
/// committed facts. Prices in ticks, quantities in lots.
#[derive(Clone)]
pub struct ControlInputs<'a> {
    pub now_ns: u64,
    /// Official Mark ticks the valuation prices (`State::valuation_mark_ticks`).
    pub mark_domain_ticks: Interval,
    pub inventory_lots: i64,
    pub touch: Touch,
    pub(crate) venue_passive_touch_atoms: Option<(i64, i64)>,
    pub(crate) venue_quote_bounds_atoms: Option<[i128; 2]>,
    pub book: &'a crate::facts::Book,
    pub contract: &'a crate::contracts::Contract,
    pub tick_atoms: i64,
    pub lot_atoms: i64,
    pub memory_h: Vec<Vec<f64>>,
    pub features: Vec<f64>,
    pub orders: Vec<OrderBelief>,
    /// Every unresolved command that still owns an order, including waiting
    /// commands: its order keeps its obligation and is valued in flight.
    pub(crate) pending: Vec<PendingCommand>,
    pub(crate) reachable_inventory_lots: [i64; 2],
    pub(crate) own_price_bounds: Vec<(i8, i64)>,
    /// The support [lower, upper] of the lots by which the inventory at the
    /// cut differs from the booked position: unbooked executions of
    /// unsettled terminal reports and the possible fills of protective
    /// reduce-only orders and Reduce commands
    /// (`State::unallocated_inventory_lots`). Unknown when an unsettled
    /// report names no order of the Core.
    pub(crate) unallocated: std::result::Result<[i64; 2], String>,
    /// Additional Post capacity before checking price-specific rules.
    /// None excludes the direction by mandate. Some(0) still permits Amend.
    pub bid_lots: Option<i64>,
    pub ask_lots: Option<i64>,
    pub amend_allowed: bool,
    pub cancel_allowed: bool,
    pub money_per_lot_tick: f64,
    pub capital_money: f64,
    /// Venue requests still admissible for economic commands at the cut.
    pub request_headroom: u32,
    /// Each fixed request window at the cut and what one economic Post,
    /// Cancel and Amend costs in it (final design §4). Unknown (Err) without
    /// the window's server-counter baseline.
    pub(crate) request_windows: std::result::Result<Vec<RequestWindow>, String>,
    /// Next official Funding settlement on the decision clock.
    pub funding_review_limit_ns: u64,
    pub seconds_to_expiry: f64,
    pub next_order_id: u64,
    pub next_command_id: u64,
}

/// One fixed request window at the cut with the cost of one economic Post,
/// Cancel and Amend in it (0: not charged there).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestWindow {
    pub state: crate::request_budget::WindowState,
    pub costs: [u64; 3],
}

impl RequestWindow {
    /// Commands of `operation` the window still admits: n of W(n, τ).
    pub fn admits(&self, operation: CommandOperation) -> Option<u64> {
        let cost = self.costs[match operation {
            CommandOperation::Post => 0,
            CommandOperation::Cancel => 1,
            CommandOperation::Amend => 2,
        }];
        (cost > 0).then(|| self.state.remaining / cost)
    }
}

/// The law of future economic command opportunities at one inventory under
/// the published reference policy (`inventory::OpportunityLaw::from_inventory`):
/// their arrival rate λ (1/s) and the law of the advantage one request
/// brings, (share, A).
pub(crate) type OpportunityLaw = (f64, Vec<(f64, f64)>);

/// The most requests one plan spends in one window (a Post and the Post
/// that follows it).
const PLAN_REQUESTS: u64 = 2;

/// For every r <= m, the r-th falling factorial of a Poisson count N
/// has mean λ^r. Markov's inequality bounds P(N >= m) by the product
/// λ/m * ... * λ/(m-r+1). Stop once the upper bound suffices to omit
/// this count from the ODE. Round each operation outwards, including
/// the conversion of a possibly large integer denominator.
fn poisson_tail_bound(mean_upper: f64, mut m: u64, work: &mut dyn SolverWork) -> Result<f64> {
    let mut upper = 1.0;
    while m > 0 && upper > f64::EPSILON / PLAN_REQUESTS as f64 {
        let denominator = (m as f64).next_down();
        if denominator <= mean_upper { break; }
        work.charge(1)?;
        let factor = (mean_upper / denominator).next_up();
        upper = (upper * factor).next_up().min(upper);
        m -= 1;
    }
    Ok(upper)
}

/// The continuation value of a request window's quota (final design §4,
/// §17 "额度续值"): W(n, τ) is the optimal total of the future requests
/// that n remaining requests can still serve before the window resets in
/// τ seconds, and the quota cost of spending k now is W(n, τ) − W(n − k, τ).
/// With opportunities arriving at rate λ, each worth A to one request,
/// taken when A exceeds the marginal value of a request,
///   ∂W(n, τ)/∂τ = λ E[(A − (W(n, τ) − W(n − 1, τ)))⁺],  W(0, ·) = W(·, 0) = 0
/// (the equation of PR #634 for §17 C4). Solved once per window and
/// decision; every cost is read from it.
///
/// The n-th remaining request is used only if at least n opportunities
/// arrive before the reset, so W(n) − W(n − 1) ≤ A⁺_max P(N ≥ n), N ~
/// Poisson(λτ): a cost whose k A⁺_max P(N ≥ n − k + 1) is below the
/// binary64 precision of A⁺_max is enclosed by that positive bound. The equation
/// for W(j) involves W(1..j) only, so it is integrated for the counts up
/// to the first that bounds every plan's cost below that precision:
/// the same values. Integration is RK4 with step doubling: the step is
/// halved until the two results agree to the square root of binary64
/// precision of A⁺_max, and their difference is the error.
pub(crate) struct QuotaTable {
    top: f64,
    mean_upper: f64,
    /// W(1..), and the accumulated numeric error.
    values: Vec<f64>,
    error: f64,
}

impl QuotaTable {
    pub(crate) fn solve(law: &OpportunityLaw, most: u64, tau: f64, work: &mut dyn SolverWork) -> Result<Self> {
        let (lambda, advantages) = law;
        let top = advantages.iter().map(|&(_, advantage)| advantage).fold(0.0, f64::max);
        if !(lambda.is_finite() && *lambda >= 0.0 && tau.is_finite() && tau >= 0.0 && top.is_finite())
            || advantages.iter().any(|&(share, advantage)| !(share.is_finite() && share >= 0.0 && advantage.is_finite()))
        {
            return Err("Unknown: invalid opportunity law".into());
        }
        let mean_upper = if *lambda == 0.0 || tau == 0.0 { 0.0 } else { (lambda * tau).next_up() };
        let mut table = Self { top, mean_upper, values: Vec::new(), error: 0.0 };
        if top <= 0.0 || mean_upper == 0.0 || most == 0 {
            return Ok(table);
        }
        // The counts read: n ≤ `most`, and below the first m whose tail
        // makes every plan's cost negligible (n − k + 1 < m, k ≤ PLAN_REQUESTS).
        let negligible = |m: u64, work: &mut dyn SolverWork| -> Result<bool> {
            Ok(poisson_tail_bound(mean_upper, m, work)? <= f64::EPSILON / PLAN_REQUESTS as f64)
        };
        let (mut low, mut high) = (1_u64, most.saturating_add(1));
        if negligible(high, work)? {
            while low < high {
                let middle = low + (high - low) / 2;
                if negligible(middle, work)? { high = middle } else { low = middle + 1 }
            }
        }
        let size = usize::try_from(most.min(high.saturating_add(PLAN_REQUESTS))).map_err(|_| "window quota overflow")?;
        reserve_solver_items::<f64>(work, size.saturating_mul(12))?;
        // E[(A − m)⁺] = Σ_{A > m} share (A − m) = S₁(m) − m S₀(m), with S₀
        // and S₁ the sums of share and of share × A over the atoms above
        // m: the atoms in increasing advantage with those suffix sums, read
        // at one binary search per count instead of one pass over the atoms.
        // Every term of the sum is positive, so the difference of the two
        // suffix sums errs by a few units of binary64 precision of A⁺_max,
        // far inside the integration's own tolerance below.
        work.charge(advantages.len().saturating_mul(usize::BITS as usize - advantages.len().leading_zeros() as usize + 1))?;
        reserve_solver_items::<[f64; 2]>(work, advantages.len().saturating_mul(2).saturating_add(1))?;
        let mut atoms: Vec<[f64; 2]> = advantages.iter().map(|&(share, advantage)| [advantage, share]).collect();
        atoms.sort_unstable_by(|left, right| left[0].total_cmp(&right[0]));
        let mut above = vec![[0.0_f64; 2]; atoms.len() + 1];
        for (index, &[advantage, share]) in atoms.iter().enumerate().rev() {
            above[index] = [above[index + 1][0] + share, above[index + 1][1] + share * advantage];
        }
        let search = usize::BITS as usize - atoms.len().leading_zeros() as usize + 1;
        let rate = |w: &[f64], out: &mut [f64]| {
            for index in 0..w.len() {
                let below = if index == 0 { 0.0 } else { w[index - 1] };
                let marginal = w[index] - below;
                let [mass, money] = above[atoms.partition_point(|atom| atom[0] <= marginal)];
                out[index] = lambda * (money - marginal * mass).max(0.0);
            }
        };
        let rk4 = |w: &[f64], h: f64, work: &mut dyn SolverWork| -> Result<Vec<f64>> {
            work.charge(size.saturating_mul(4 * search))?;
            let (mut k1, mut k2, mut k3, mut k4) = (vec![0.0; size], vec![0.0; size], vec![0.0; size], vec![0.0; size]);
            rate(w, &mut k1);
            let step = |base: &[f64], slope: &[f64], scale: f64| base.iter().zip(slope).map(|(b, s)| b + scale * s).collect::<Vec<_>>();
            rate(&step(w, &k1, h / 2.0), &mut k2);
            rate(&step(w, &k2, h / 2.0), &mut k3);
            rate(&step(w, &k3, h), &mut k4);
            Ok((0..size).map(|i| w[i] + h / 6.0 * (k1[i] + 2.0 * k2[i] + 2.0 * k3[i] + k4[i])).collect())
        };
        let tolerance = f64::EPSILON.sqrt() * top;
        let (mut w, mut at, mut error) = (vec![0.0; size], 0.0_f64, 0.0_f64);
        // The rate of change is at most λ A⁺_max: one step of that size
        // moves W by at most the scale of an advantage.
        let mut h = tau.min(1.0 / lambda);
        while at < tau {
            h = h.min(tau - at);
            let full = rk4(&w, h, work)?;
            let half = rk4(&rk4(&w, h / 2.0, work)?, h / 2.0, work)?;
            let difference = full.iter().zip(&half).map(|(a, b)| (a - b).abs()).fold(0.0, f64::max);
            if difference > tolerance && h > tau * f64::EPSILON {
                h /= 2.0;
                continue;
            }
            w = half;
            at += h;
            error += difference;
            if difference < tolerance / 32.0 {
                h *= 2.0;
            }
        }
        table.values = w;
        table.error = error;
        Ok(table)
    }

    /// W(n, τ) − W(n − k, τ) with its numeric error, [lower, upper], money.
    pub(crate) fn cost(&self, n: u64, k: u64, work: &mut dyn SolverWork) -> Result<[f64; 2]> {
        if k == 0 {
            return Ok([0.0, 0.0]);
        }
        if k > n || k > PLAN_REQUESTS {
            return Err("a command spends more of a window than it has left".into());
        }
        if self.top <= 0.0 || self.mean_upper == 0.0 {
            return Ok([0.0, 0.0]);
        }
        let tail = poisson_tail_bound(self.mean_upper, n - k + 1, work)?;
        if tail <= f64::EPSILON / PLAN_REQUESTS as f64 {
            // k is one or two, so scaling this probability by k is exact.
            return Ok([0.0, (self.top * (k as f64 * tail)).next_up()]);
        }
        let at = |count: u64| -> Result<f64> {
            if count == 0 { return Ok(0.0); }
            self.values.get(usize::try_from(count - 1).map_err(|_| "window quota overflow")?).copied()
                .ok_or_else(|| "window quota table does not cover the count".into())
        };
        let cost = at(n)? - at(n - k)?;
        Ok([(cost - 2.0 * self.error).max(0.0), cost + 2.0 * self.error])
    }
}

/// One unresolved Post, Cancel or Amend at the cut (final design §6: the
/// old order can still fill until the command takes effect).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct PendingCommand {
    pub order_id: u64,
    pub operation: CommandOperation,
    /// The cut of the decision that prepared the command.
    pub since_ns: u64,
    /// The requested price (ticks) and total lots of an Amend.
    pub amend: Option<(i64, i64)>,
}

impl ControlInputs<'_> {
    /// The quota table of every request window at the cut, solved once per
    /// decision for the most commands any operation can still spend in it
    /// (`QuotaTable`). None for a window no economic command is charged in.
    /// Unknown without the windows' state, or without the published
    /// opportunity law `law` at the inventory when a window charges a command.
    pub(crate) fn quota_tables(
        &self, law: &std::result::Result<OpportunityLaw, String>, work: &mut dyn SolverWork,
    ) -> Result<Vec<Option<QuotaTable>>> {
        let windows = self.request_windows.as_ref().map_err(|reason| -> String { reason.clone() })?;
        let mut tables = Vec::with_capacity(windows.len());
        for window in windows {
            let most = [CommandOperation::Post, CommandOperation::Cancel, CommandOperation::Amend].into_iter()
                .filter_map(|operation| window.admits(operation)).max();
            tables.push(match most {
                None => None,
                Some(most) => {
                    let law = law.as_ref().map_err(|reason| -> String { reason.clone() })?;
                    Some(QuotaTable::solve(law, most, window.state.to_reset_ms as f64 / 1e3, work)?)
                }
            });
        }
        Ok(tables)
    }

    /// The quota cost of spending `k` more requests of `operation` when
    /// `spent` of them are already spent ahead in the same plan, enclosed
    /// over the windows that charge it: at least the largest window's cost
    /// and at most their sum (each window is its own scarce constraint).
    /// No window charges it: zero.
    pub(crate) fn quota(
        &self, tables: &[Option<QuotaTable>], operation: CommandOperation, spent: u64, k: u64, work: &mut dyn SolverWork,
    ) -> Result<[f64; 2]> {
        let windows = self.request_windows.as_ref().map_err(|reason| -> String { reason.clone() })?;
        let mut cost = [0.0_f64, 0.0];
        for (window, table) in windows.iter().zip(tables) {
            let (Some(admitted), Some(table)) = (window.admits(operation), table) else { continue };
            let n = admitted.checked_sub(spent).ok_or("a plan spends more of a window than it has left")?;
            let [lower, upper] = table.cost(n, k, work)?;
            cost = [cost[0].max(lower), cost[1] + upper];
        }
        Ok(cost)
    }

    /// Commands of `operation` the cut's request windows still admit
    /// before the first of them resets: the fewest over the windows that
    /// charge it, with the pending-command capacity. Hard legal domain
    /// (final design §2.2); None when a window lacks its server-counter
    /// baseline, which leaves admission to the Core's own check of the
    /// command.
    pub(crate) fn admitted(&self, operation: CommandOperation) -> Option<u64> {
        let windows = self.request_windows.as_ref().ok()?;
        Some(windows.iter().filter_map(|window| window.admits(operation))
            .fold(u64::from(self.request_headroom), u64::min))
    }

    /// Prove from the current order and venue constraints that Keep is the
    /// only ordinary action. Pending or ambiguous obligations need reconciliation.
    pub(crate) fn only_wait_is_admissible(&self) -> Result<bool> {
        if self.unallocated != Ok([0, 0]) || !self.pending.is_empty() {
            return Ok(false);
        }
        let mut occupied = [false; 2];
        for order in self.orders.iter().filter(|order| order.remaining_lots > 0) {
            if !order.resting || order.command_pending || order.reduce_only || !matches!(order.side, -1 | 1) {
                return Ok(false);
            }
            if std::mem::replace(&mut occupied[usize::from(order.side < 0)], true) {
                return Ok(false);
            }
        }
        if occupied == [false; 2] && !self.own_price_bounds.is_empty() {
            return Ok(false);
        }
        if self.request_headroom == 0 {
            return Ok(true);
        }
        let can_amend = self.amend_allowed && occupied.into_iter().zip([self.bid_lots, self.ask_lots])
            .any(|(present, capacity)| present && capacity.is_some());
        if (occupied.contains(&true) && self.cancel_allowed) || can_amend {
            return Ok(false);
        }
        if occupied == [true; 2] || !self.contract.capabilities.post_only {
            return Ok(true);
        }
        let limits = &self.contract.limits;
        let minimum = if limits.max_price > 0 {
            self.contract.minimum_post_lots(limits.max_price)?
        } else {
            1 + (limits.min_quantity.max(1) - 1) / self.lot_atoms
        };
        Ok(occupied.into_iter().zip([self.bid_lots, self.ask_lots])
            .all(|(present, room)| present || room.is_none_or(|capacity| capacity < minimum)))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    Keep,
    Cancel {
        order_id: u64,
    },
    Post {
        side: i8,
        price_ticks: i64,
        lots: i64,
    },
    Amend {
        order_id: u64,
        price_ticks: i64,
        total_lots: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub label: String,
    pub kind: CandidateKind,
    pub plan: Plan,
    pub risk_increasing: bool,
    pub requests: u32,
}

/// The frozen side of one decision's fill forecast (final design §12): the
/// order the forecast is about, the same forecast under the base law (the
/// public laws without the private calibration: removal odds 1 and no
/// fill-conditional price residual; the command laws have no other base
/// law and are the same in both), the expected price change carried by the
/// filled lots under each, and the scalars the label is measured against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForecastLabel {
    /// The resting order the forecast is about; None for a new Post, whose
    /// identity is in the decision's plan.
    #[serde(deserialize_with = "Option::deserialize")]
    pub order_id: Option<u64>,
    pub side: i8,
    pub price_ticks: i64,
    /// Q: the lots the forecast's order can fill.
    pub lots: i64,
    pub base: FillMoments,
    /// E[Σ_k ΔM̃ · 1{lot k filled}] over the step, ticks × lots: under the
    /// released law (with the private residual) and under the base law.
    pub lot_change_ticks: f64,
    pub base_lot_change_ticks: f64,
    /// M̃ at the cut (`InventoryReview::point_reference_ticks`), ticks: the
    /// coordinate of the price changes above.
    pub reference_ticks: f64,
    /// The signed Maker fee per filled lot the valuation charged, money.
    pub fee_money_per_lot: f64,
    /// The other side's order resting through the same step, when there is
    /// one (final design §12: both sides' fills share one probability mass).
    #[serde(deserialize_with = "Option::deserialize")]
    pub other_side: Option<OtherSideForecast>,
}

/// The opposite side of a two-sided step: its point fill probability and
/// fill lots, and the joint P(F_b > 0, F_a > 0) and E[F_bF_a]. A live row
/// is one aggregate trade with one aggressor, which reaches at most one
/// side, so both are zero on every row and in the step: the joint the
/// valuation uses, frozen so its Fréchet bounds can be checked against the
/// marginals and the realized fills.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OtherSideForecast {
    pub order_id: u64,
    pub probability: f64,
    pub lots: f64,
    pub joint_probability: f64,
    pub joint_lots: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evaluated {
    pub candidate: Candidate,
    /// J(a) − J(Keep/Wait): the candidate's total advantage over the
    /// baseline on the common finite-horizon objective, money. Never a rate.
    /// A point when every command outcome has a point law; otherwise its
    /// envelope over the support of the unknown outcome masses, each end
    /// paired with the baseline under the same masses
    /// (`Decision::outcome_support`).
    pub score: Interval,
    pub elapsed_seconds: Interval,
    pub rows: usize,
    /// Fill forecast from the same command branches used to compute value.
    #[serde(deserialize_with = "Option::deserialize")]
    pub command_fill_forecast: Option<FillMoments>,
    /// What the decision froze beside that forecast for its matured label
    /// (final design §12, #409 M4).
    #[serde(deserialize_with = "Option::deserialize")]
    pub forecast_label: Option<ForecastLabel>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    /// The no-request baseline (Keep) when no candidate has a positive estimate.
    Baseline,
    /// The index into `Decision::evaluated`.
    Candidate(usize),
    /// The ranking against the baseline is not resolved by the enclosures.
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DesiredQuote {
    key: OrderKey,
    side: i8,
    price_ticks: i64,
    remaining_lots: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesiredState {
    orders: Vec<DesiredQuote>,
    reachable_inventory_lots: [i64; 2],
}

impl DesiredState {
    fn at_cut(inputs: &ControlInputs<'_>) -> Self {
        let mut orders: Vec<_> = inputs.orders.iter().filter(|order| order.remaining_lots > 0)
            .map(|order| DesiredQuote {
                key: OrderKey { id: order.order_id, generation: order.generation },
                side: order.side,
                price_ticks: order.price_ticks,
                remaining_lots: order.remaining_lots,
            }).collect();
        orders.sort_unstable_by_key(|quote| (quote.key.id, quote.key.generation));
        Self { orders, reachable_inventory_lots: inputs.reachable_inventory_lots }
    }

    fn propose(&self, inputs: &ControlInputs<'_>, candidate: &Candidate) -> Result<Self> {
        let mut target = self.clone();
        let (quote, extra) = match candidate.kind {
            CandidateKind::Keep => return Ok(target),
            CandidateKind::Cancel { order_id } => {
                let index = self.working_order_index(inputs, order_id)?;
                target.orders.remove(index);
                // The old order remains executable until cancellation is confirmed.
                return Ok(target);
            }
            CandidateKind::Post { side, price_ticks, lots } => {
                let [Command { action: Action::Post { key, .. }, .. }] = candidate.plan.commands.as_slice() else {
                    return Err("post target lacks a reserved order identity".into());
                };
                if self.orders.iter().any(|order| order.key.id == key.id) {
                    return Err("post target reuses a working order identity".into());
                }
                (DesiredQuote { key: key.clone(), side, price_ticks, remaining_lots: lots }, lots)
            }
            CandidateKind::Amend { order_id, price_ticks, total_lots } => {
                let index = self.working_order_index(inputs, order_id)?;
                let previous = target.orders.remove(index);
                let filled = inputs.orders.iter().find(|order| order.order_id == order_id
                    && order.generation == previous.key.generation)
                    .ok_or("missing amendment working order")?.filled_lots;
                let remaining_lots = total_lots.checked_sub(filled).ok_or("amendment quantity overflow")?;
                let extra = remaining_lots.saturating_sub(previous.remaining_lots).max(0);
                let generation = previous.key.generation.checked_add(1).ok_or("order generation overflow")?;
                (DesiredQuote {
                    key: OrderKey { id: order_id, generation },
                    side: previous.side, price_ticks, remaining_lots,
                }, extra)
            }
        };
        if !matches!(quote.side, -1 | 1) || quote.price_ticks <= 0 || quote.remaining_lots <= 0 {
            return Err("invalid desired quote".into());
        }
        let side = usize::from(quote.side > 0);
        target.reachable_inventory_lots[side] = target.reachable_inventory_lots[side]
            .checked_add(i64::from(quote.side) * extra).ok_or("desired exposure overflow")?;
        if target.orders.iter().any(|other| other.side == quote.side)
            || target.orders.len() >= 2
        {
            return Err("ordinary target exceeds one quote per side".into());
        }
        target.orders.push(quote);
        target.orders.sort_unstable_by_key(|quote| (quote.key.id, quote.key.generation));
        Ok(target)
    }

    fn working_order_index(&self, inputs: &ControlInputs<'_>, order_id: u64) -> Result<usize> {
        if inputs.pending.iter().any(|command| command.order_id == order_id) {
            return Err("target order has an unresolved command".into());
        }
        let old = inputs.orders.iter().find(|order| order.order_id == order_id && order.resting
            && !order.command_pending && order.remaining_lots > 0)
            .ok_or("target has no confirmed working order")?;
        self.orders.iter().position(|quote| quote.key.id == order_id && quote.key.generation == old.generation)
            .ok_or_else(|| "target has no matching working order generation".into())
    }

    fn plan_from(&self, working: &Self, inputs: &ControlInputs<'_>, command_id: u64) -> Result<Plan> {
        let mut removed = working.orders.iter().filter(|quote| !self.orders.contains(quote));
        let mut added = self.orders.iter().filter(|quote| !working.orders.contains(quote));
        let (old, new) = (removed.next(), added.next());
        if removed.next().is_some() || added.next().is_some() {
            return Err("desired order set has no evaluated single-command transition".into());
        }
        let action = match (old, new) {
            (None, None) => return Ok(Plan::default()),
            (None, Some(quote)) => Action::Post {
                key: quote.key.clone(),
                side: quote.side,
                price: quote.price_ticks,
                lots: quote.remaining_lots,
            },
            (Some(quote), None) => Action::Cancel { key: quote.key.clone() },
            (Some(old), Some(new)) if old.key.id == new.key.id && old.side == new.side => {
                let working_order = inputs.orders.iter()
                    .find(|order| order.order_id == old.key.id && order.generation == old.key.generation)
                    .ok_or("desired amendment has no working order generation")?;
                Action::Amend {
                    key: old.key.clone(),
                    new_generation: new.key.generation,
                    price: new.price_ticks,
                    total_lots: new.remaining_lots.checked_add(working_order.filled_lots)
                        .ok_or("desired amendment total overflow")?,
                }
            }
            _ => return Err("desired replacement lacks an evaluated command sequence".into()),
        };
        let plan = Plan { commands: vec![Command { id: command_id, after_ack: Vec::new(), action }] };
        plan.validate()?;
        Ok(plan)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EconomicQualification {
    NotApplicable,
    PositiveEstimatedAdvantage,
    /// A Cancel of a resting order whose queue has no law at this cut (no
    /// queue belief, or a position beyond the continuation the cut could
    /// solve): its Keep cannot be valued, so no advantage is claimed for or
    /// against it. The order's obligation stays real until the venue
    /// confirms the cancel; the legal protection is to cancel it, and the
    /// side is valued again from an identifiable entry afterwards (final
    /// design §7: model missing is not no advantage). Risk-reducing only.
    QueueLawMissing,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub now_ns: u64,
    pub model_sha256: String,
    /// Economic snapshot identity.
    pub basis_sha256: String,
    pub evaluated: Vec<Evaluated>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub evaluated_count: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub omission_count: Option<usize>,
    pub baseline: usize,
    pub choice: Choice,
    /// The economically selected resting inventory obligations, before venue execution.
    #[serde(deserialize_with = "Option::deserialize")]
    pub desired_state: Option<DesiredState>,
    /// When the step is reviewed at the latest (ns).
    pub review_ns: u64,
    /// Candidates generated but not evaluated, with the reason.
    pub omissions: Vec<(String, String)>,
    pub horizon_seconds: f64,
    pub economic_qualification: EconomicQualification,
    /// Scheduling signal from inventory sensitivity or a possible ranking change.
    pub continuation_affects_choice: bool,
    /// Coverage of the live price × quantity scan (#407 K7).
    #[serde(deserialize_with = "Option::deserialize")]
    pub live_scan: Option<LiveScanCoverage>,
    /// Theo, inventory marginals, curvature and the quote geometry of the
    /// chosen action, from the same scan (#407 K7).
    #[serde(deserialize_with = "Option::deserialize")]
    pub live_surface: Option<LiveSurface>,
    /// Present when a command outcome had no point law at this cut: every
    /// candidate was then judged over the support of that outcome's mass
    /// and `Evaluated::score` is the envelope of its advantage (#407 K7).
    #[serde(deserialize_with = "Option::deserialize")]
    pub outcome_support: Option<OutcomeSupport>,
    /// The winner's advantage over the baseline and the bound on its
    /// computation error (`AdvantageBound`); None without a command.
    #[serde(deserialize_with = "Option::deserialize")]
    pub advantage: Option<AdvantageBound>,
    /// The live selection's state labels (R3 §11, `LiveStatus`); None
    /// where no live scan ran.
    #[serde(deserialize_with = "Option::deserialize")]
    pub live_status: Option<LiveStatus>,
    /// Set only by a revaluation of a frozen decision
    /// (`State::revalue_decision`, #409 M4): [Q(baseline), Q(action)] at
    /// its cut, money. Never recorded.
    #[serde(skip)]
    pub revaluation: Option<[f64; 2]>,
}

/// A live winner's action difference (R3 §11): its point advantage Â over
/// the baseline and ε, the certified bound on the numerical error of that
/// difference under the declared model (`Search::errors`: the reads of V
/// the two plans do not share and the thinning of the answer laws they
/// read). It was chosen because Â − ε > 0, Â taken at the least favourable
/// end of the outcome support and of every inventory of the cut.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvantageBound {
    pub advantage: f64,
    pub error: f64,
}

/// The state labels of one live selection (R3 §11). A positive advantage
/// can stand with an unproven global ranking and with an incomplete
/// search; uncovered candidates or an advantage whose sign the error
/// cannot fix are never reported as no positive edge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveStatus {
    /// A command was chosen with Â − ε > 0 against a certified ε.
    pub positive_economic_advantage: bool,
    /// A winner whose global ordering is not proven: the search is
    /// incomplete, or another valued candidate's greatest advantage plus
    /// its error reaches the winner's Â − ε (the joint command states and
    /// the follower's lag widen it).
    pub ranking_unproven: bool,
    /// Prices or pair quantities were not valued: the budget ended, the
    /// support capped a range, a published table (the held queue
    /// continuation, the value window, the covered book) ends before a
    /// candidate's reads, or a two-sided domain was left open.
    pub search_incomplete: bool,
    /// Some candidate's value is Unknown: a law without a point or support,
    /// or a difference across closed classes far from every boundary.
    pub model_unidentified: bool,
    /// Some candidate's sign is not known: a possible positive advantage
    /// within its error, a sign on either side of an error that is an
    /// empirical estimate and no certificate, or a valuation whose
    /// arithmetic failed.
    pub numerical_unresolved: bool,
    /// The whole legal domain was valued and identified, and no candidate
    /// has a possible positive advantage.
    pub no_positive_edge: bool,
}

impl Decision {
    pub fn candidate_count(&self) -> usize {
        self.evaluated_count.unwrap_or(self.evaluated.len())
    }

    pub fn omitted_count(&self) -> usize {
        self.omission_count.unwrap_or(self.omissions.len())
    }

    pub(crate) fn retain_execution_evidence(&mut self) {
        // The selected candidate owns the risk authorization and command
        // forecast. Counts feed telemetry.
        if self.evaluated.len() > 2 && self.baseline == 0 {
            self.evaluated_count = Some(self.evaluated.len());
            if let Choice::Candidate(index) = self.choice && index > 0 {
                self.evaluated.swap(1, index);
                self.choice = Choice::Candidate(1);
                self.evaluated.truncate(2);
            } else {
                self.evaluated.truncate(1);
            }
        }
        if self.omissions.len() > 4 {
            self.omission_count = Some(self.omissions.len());
            self.omissions.truncate(4);
        }
    }

    pub fn requests_learner_refresh(&self) -> bool {
        self.continuation_affects_choice
    }

    pub fn chosen(&self) -> Option<&Evaluated> {
        match self.choice {
            Choice::Candidate(index) => self.evaluated.get(index),
            _ => None,
        }
    }

    /// An economic command is admitted only with the positive point
    /// advantage over Keep/Wait that the live decision computed at its own
    /// cut (#407 K7): `Q(a) − Q(Keep/Wait) > 0` with the published values.
    /// A protective Cancel of an order without a queue law
    /// (`EconomicQualification::QueueLawMissing`).
    pub(crate) fn protective_cancel_matches(&self, chosen: &Evaluated) -> bool {
        self.economic_qualification == EconomicQualification::QueueLawMissing
            && matches!(chosen.candidate.kind, CandidateKind::Cancel { .. })
            && !chosen.candidate.risk_increasing
            && chosen.score == Interval::point(0.0)
    }

    pub(crate) fn economic_admission_matches(&self, chosen: &Evaluated) -> bool {
        let score = chosen.score;
        // The winner's advantage, the least over the valued support, signed
        // beyond its error (R3 §11).
        score.validate().is_ok()
            && self.advantage.is_some_and(|bound| bound.advantage - bound.error > 0.0 && score.contains(bound.advantage))
            && self.economic_qualification == EconomicQualification::PositiveEstimatedAdvantage
    }

    pub(crate) fn selected_plan(&self, inputs: &ControlInputs<'_>) -> Result<Plan> {
        let chosen = self.chosen().ok_or("execution plan requires a chosen candidate")?;
        let [command] = chosen.candidate.plan.commands.as_slice() else {
            return Err("selected economic transition must have one evaluated command".into());
        };
        let desired = self.desired_state.as_ref().ok_or("economic decision lacks its desired state")?;
        let working = DesiredState::at_cut(inputs);
        if working.propose(inputs, &chosen.candidate)? != *desired {
            return Err("desired order set or exposure changed after valuation".into());
        }
        let plan = desired.plan_from(&working, inputs, command.id)?;
        if plan != chosen.candidate.plan {
            return Err("desired state differs from the economically evaluated transition".into());
        }
        Ok(plan)
    }
}

/// Passive tick range before intersecting it with observed depth.
fn passive_price_ticks(
    inputs: &ControlInputs<'_>,
    side: i8,
) -> std::ops::RangeInclusive<i64> {
    let (Some((venue_bid, venue_ask)), Some([minimum_ask, maximum_bid])) =
        (inputs.venue_passive_touch_atoms, inputs.venue_quote_bounds_atoms)
    else {
        return std::ops::RangeInclusive::new(1, 0);
    };
    let tick = i128::from(inputs.tick_atoms);
    let limits = &inputs.contract.limits;
    let ceiling_tick = |atoms: i128| atoms / tick + i128::from(atoms % tick != 0);
    let (mut low, mut high) = if side > 0 {
        let opposite = inputs.own_price_bounds.iter()
            .filter_map(|&(side, price)| (side < 0).then_some(price))
            .fold(inputs.touch.ask_ticks, i64::min);
        let upper = (i128::from(opposite) - 1)
            .min((i128::from(venue_ask) - 1) / tick)
            .min(maximum_bid / tick);
        (1, upper)
    } else {
        let opposite = inputs.own_price_bounds.iter()
            .filter_map(|&(side, price)| (side > 0).then_some(price))
            .fold(inputs.touch.bid_ticks, i64::max);
        let lower = (i128::from(opposite) + 1)
            .max(i128::from(venue_bid) / tick + 1)
            .max(ceiling_tick(minimum_ask));
        (lower, i128::from(i64::MAX) / tick)
    };
    low = low.max(1).max(ceiling_tick(i128::from(limits.min_price)));
    if limits.max_price > 0 {
        high = high.min(i128::from(limits.max_price) / tick);
    }
    high = high.min(i128::from(i64::MAX) / tick);
    if low > high {
        return std::ops::RangeInclusive::new(1, 0);
    }
    low as i64..=high as i64
}

fn covered_price_ticks(
    inputs: &ControlInputs<'_>, side: i8, prices: &std::ops::RangeInclusive<i64>,
) -> Option<std::ops::RangeInclusive<i64>> {
    let coverage = inputs.book.coverage.as_ref().filter(|_| inputs.book.invalid.is_none())?;
    let tick = inputs.tick_atoms;
    let floor = coverage.bid_floor.div_euclid(tick) + i64::from(coverage.bid_floor.rem_euclid(tick) != 0);
    Some(if side > 0 {
        (*prices.start()).max(floor)..=*prices.end()
    } else {
        *prices.start()..=(*prices.end()).min(coverage.ask_ceiling / tick)
    })
}

/// Build the bounded quote batch used by the Learner’s reference continuation.
/// Live Trader decisions use `optimize_live_quotes` and retain only an incumbent.
pub(crate) fn quote_candidates_with_work(
    inputs: &ControlInputs<'_>, model: &Model, work: &mut dyn SolverWork,
) -> Result<(Vec<Candidate>, [bool; 2])> {
    let mut candidates = Vec::new();
    reserve_candidate_batch(work, &mut candidates, 1)?;
    candidates.push(Candidate {
        label: "keep".into(),
        kind: CandidateKind::Keep,
        plan: Plan::default(),
        risk_increasing: false,
        requests: 0,
    });
    let complete = visit_posts(inputs, model, [false; 2], work, |candidate, work| {
        reserve_candidate_batch(work, &mut candidates, 1)?;
        candidates.push(candidate);
        Ok(())
    })?;
    Ok((candidates, complete))
}

/// One executable Post price with its legal quantity range.
#[derive(Debug, Clone, Copy)]
struct PostRow {
    side: i8,
    price: i64,
    price_atoms: i64,
    minimum: i64,
    max_lots: i64,
    certified: bool,
}

impl PostRow {
    fn legal(&self, inputs: &ControlInputs<'_>, lots: i64) -> Result<bool> {
        let atoms = lots.checked_mul(inputs.lot_atoms).ok_or("quote quantity overflow")?;
        Ok(inputs.contract.limits.check(self.price_atoms, atoms, false).is_ok())
    }

    fn visit_lots(
        &self, inputs: &ControlInputs<'_>, lots: i64, work: &mut dyn SolverWork,
        visit: &mut dyn FnMut(Candidate, &mut dyn SolverWork) -> Result<()>,
    ) -> Result<()> {
        if lots < self.minimum || lots > self.max_lots { return Ok(()); }
        work.charge(1)?;
        if self.certified || self.legal(inputs, lots)? {
            reserve_live_candidate_storage(work, 1)?;
            visit(post_candidate(self.side, self.price, lots, inputs.next_order_id, inputs.next_command_id), work)?;
        }
        Ok(())
    }
}

/// The largest Post a side can carry at this cut: its capacity, the
/// support's largest order and the venue's quantity cap. None without post
/// only, without a request left in every window, or without capacity on
/// the side.
pub(crate) fn post_side_max_lots(inputs: &ControlInputs<'_>, model: &Model, side: i8) -> Option<i64> {
    if !inputs.contract.capabilities.post_only || inputs.request_headroom == 0
        || inputs.admitted(CommandOperation::Post) == Some(0)
    {
        return None;
    }
    let capacity = if side > 0 { inputs.bid_lots } else { inputs.ask_lots }?;
    Some(capacity.min(model.support.maximum_order_lots).min(inputs.contract.limits.max_quantity / inputs.lot_atoms))
}

/// The terms of a Post at one price at this cut, pure in the inputs:
/// (the venue minimum at the price, the side's largest Post
/// `post_side_max_lots`, whether the price is generated: passive, inside
/// the covered book, with displayed depth there, and the minimum within the
/// largest). None without a Post on the side. The one test of every Post
/// generator (`visit_post_rows`, `post_generated`).
pub(crate) fn post_price_terms(inputs: &ControlInputs<'_>, model: &Model, side: i8, price: i64) -> Result<Option<(i64, i64, bool)>> {
    let Some(max_lots) = post_side_max_lots(inputs, model, side) else { return Ok(None) };
    let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
    let minimum = inputs.contract.minimum_post_lots(price_atoms)?;
    let passive = passive_price_ticks(inputs, side);
    let generated = minimum <= max_lots && passive.contains(&price)
        && covered_price_ticks(inputs, side, &passive).is_some_and(|covered| covered.contains(&price))
        && super::execution::covered_depth_lots(inputs.book, side, price_atoms, inputs.lot_atoms).is_some();
    Ok(Some((minimum, max_lots, generated)))
}

/// What one side's Post price domain gave (#407 K7).
#[derive(Debug, Clone, Copy)]
struct PostSide {
    /// Every legal price of the side was visited: none lacked depth coverage.
    complete: bool,
    /// Covered prices whose venue minimum exceeds the side's capacity.
    without_quantity: u32,
    /// Covered ticks left unvisited when the scan ran out of resources.
    uncovered: u32,
    budget_ended: bool,
    bounded: u32,
    capped: u32,
}

fn tick_count(range: &std::ops::RangeInclusive<i64>) -> u32 {
    u32::try_from((i128::from(*range.end()) - i128::from(*range.start()) + 1).max(0)).unwrap_or(u32::MAX)
}

/// Pull the working/previously leading ticks forward, then cover each remaining tick once.
fn price_order(range: std::ops::RangeInclusive<i64>, descending: bool, hints: [Option<i64>; 2]) -> impl Iterator<Item = i64> {
    let first = hints[0].filter(|p| range.contains(p));
    let second = hints[1].filter(|p| Some(*p) != first && range.contains(p));
    let mut rest = range;
    first.into_iter().chain(second).chain(std::iter::from_fn(move || loop {
        let p = if descending { rest.next_back()? } else { rest.next()? };
        if Some(p) != first && Some(p) != second { return Some(p) }
    }))
}

/// The venue minimum is nonincreasing in price. Count the prefix without
/// an admissible quantity without evaluating or visiting its price rows.
fn below_minimum(inputs: &ControlInputs<'_>, range: &std::ops::RangeInclusive<i64>, cap: i64) -> Result<u32> {
    let (mut low, mut end) = (i128::from(*range.start()), i128::from(*range.end()) + 1);
    while low < end {
        let middle = low + (end - low) / 2;
        let atoms = (middle as i64).checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
        if inputs.contract.minimum_post_lots(atoms)? > cap { low = middle + 1 } else { end = middle }
    }
    Ok(u32::try_from(low - i128::from(*range.start())).unwrap_or(u32::MAX))
}

/// Visit the executable Post prices of one side with depth coverage, one
/// price row at a time, straight from the cut's legal domain: the passive
/// tick range of the venue and the own obligations, the depth coverage, and
/// at each price the venue minimum and the side's largest Post
/// (`post_price_terms`, the one test of every Post generator). No price ×
/// quantity list is built. `nearest_first` walks from the opposite side
/// outward, otherwise in tick order. The visitor returns false to end the
/// walk; the side is then not complete.
fn visit_post_rows(
    inputs: &ControlInputs<'_>, model: &Model, side: i8, nearest_first: bool, retain_partial: bool,
    live: Option<(i64, i64, Option<i64>)>,
    work: &mut dyn SolverWork,
    visit: &mut dyn FnMut(PostRow, &mut dyn SolverWork) -> Result<bool>,
) -> Result<PostSide> {
    let mut result = PostSide { complete: true, without_quantity: 0, uncovered: 0, budget_ended: false, bounded: 0, capped: 0 };
    let Some(max_lots) = post_side_max_lots(inputs, model, side) else { return Ok(result) };
    let passive = passive_price_ticks(inputs, side);
    if passive.is_empty() {
        return Ok(result);
    }
    let highest_passive_atoms = passive.end().checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
    if max_lots < inputs.contract.minimum_post_lots(highest_passive_atoms)? {
        return Ok(result);
    }
    let Some(covered) = covered_price_ticks(inputs, side, &passive) else {
        result.complete = false;
        return Ok(result);
    };
    // The venue minimum is nonincreasing in price. An uncovered lower
    // bid range can be excluded if even its highest tick is too small.
    if covered.is_empty() || *covered.end() < *passive.end() {
        result.complete = false;
    } else if *covered.start() > *passive.start() {
        let highest_uncovered_tick = covered.start().checked_sub(1).ok_or("uncovered quote tick underflow")?;
        let highest_uncovered = highest_uncovered_tick.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
        result.complete &= max_lots < inputs.contract.minimum_post_lots(highest_uncovered)?;
    }
    // A bid is nearest the opposite side at its highest tick.
    let descending = nearest_first && side > 0;
    let mut range = covered;
    let mut hint = None;
    if let Some((reach, room, preferred)) = live {
        hint = preferred;
        let (lo, hi) = (*range.start(), *range.end());
        let tail = if side > 0 { lo..=hi.min(reach.saturating_sub(1)) } else { lo.max(reach.saturating_add(1))..=hi };
        if !tail.is_empty() {
            let minimum_above_cap = below_minimum(inputs, &tail, max_lots)?;
            result.without_quantity = below_minimum(inputs, &tail, max_lots.min(room))?;
            result.bounded = tick_count(&tail).saturating_sub(result.without_quantity);
            let capacity = if side > 0 { inputs.bid_lots } else { inputs.ask_lots };
            if capacity.is_some_and(|c| c.min(inputs.contract.limits.max_quantity / inputs.lot_atoms) > max_lots.min(room)) {
                result.capped = tick_count(&tail).saturating_sub(minimum_above_cap);
            }
        }
        range = if side > 0 { lo.max(reach)..=hi } else { lo..=hi.min(reach) };
    }
    let mut remaining = i128::from(*range.end()) - i128::from(*range.start()) + 1;
    for price in price_order(range, descending, [hint, None]) {
        if let Err(reason) = work.charge(1) {
            if !retain_partial || !solver_resource_exhausted(&reason) {
                return Err(reason);
            }
            result.complete = false;
            result.budget_ended = true;
            result.uncovered = u32::try_from(remaining).unwrap_or(u32::MAX);
            break;
        }
        remaining -= 1;
        let Some((minimum, max_lots, generated)) = post_price_terms(inputs, model, side, price)? else { break };
        if max_lots < minimum {
            result.without_quantity = result.without_quantity.saturating_add(1);
            continue;
        }
        let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
        let mut row = PostRow { side, price, price_atoms, minimum, max_lots, certified: false };
        if !generated {
            // In the covered range, minimum within the largest: only the
            // displayed depth is missing.
            result.complete &= !row.legal(inputs, max_lots)?;
            continue;
        }
        // The public same-price FIFO law values every legal quantity. At
        // fixed price, quantity and minimum notional are interval
        // constraints on exchange lots: both endpoints certify the range.
        row.certified = row.legal(inputs, minimum)? && row.legal(inputs, max_lots)?
            && inputs.lot_atoms == inputs.contract.limits.units.lot;
        if !visit(row, work)? {
            result.complete = false;
            result.uncovered = u32::try_from(remaining).unwrap_or(u32::MAX);
            break;
        }
    }
    Ok(result)
}

/// Whether `quote_candidates_with_work` would generate the Post (`side`,
/// `price` in ticks, `lots`) at this cut, without visiting the surface:
/// the same per-price test as `visit_post_rows` and `PostRow::visit_lots` (post
/// only and a request left, the side's capacity, the passive and covered
/// price range, displayed depth coverage at the price, the venue minimum
/// and the side's largest order, the contract's price and quantity limits).
pub(crate) fn post_generated(inputs: &ControlInputs<'_>, model: &Model, side: i8, price: i64, lots: i64) -> Result<bool> {
    let Some((minimum, max_lots, generated)) = post_price_terms(inputs, model, side, price)? else { return Ok(false) };
    if !generated || lots < minimum || lots > max_lots {
        return Ok(false);
    }
    let atoms = lots.checked_mul(inputs.lot_atoms).ok_or("quote quantity overflow")?;
    let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
    Ok(inputs.contract.limits.check(price_atoms, atoms, false).is_ok())
}

/// The size of the quote surface, counted without visiting it, for the
/// time plan of a reference solve (`SolvePlan`): (the Post geometries
/// `quote_candidates_with_work` can visit, the covered passive prices times
/// the quantities up to each side's largest order; the reference posts kept
/// of them, per price the smallest and largest size and the powers of two
/// between, at most ⌊log₂ max⌋ + 3).
pub(crate) fn quote_surface_size(inputs: &ControlInputs<'_>, model: &Model) -> (f64, f64) {
    [1i8, -1i8].into_iter().map(|side| {
        let Some(max_lots) = post_side_max_lots(inputs, model, side) else { return (0.0, 0.0) };
        let max_lots = max_lots.max(0);
        let passive = passive_price_ticks(inputs, side);
        let prices = covered_price_ticks(inputs, side, &passive)
            .map_or(0, |covered| covered.end().saturating_sub(*covered.start()).saturating_add(1).max(0)) as f64;
        let kept = if max_lots > 0 { f64::from(max_lots.ilog2()) + 3.0 } else { 0.0 };
        (prices * max_lots as f64, prices * kept.min(max_lots as f64))
    }).fold((0.0, 0.0), |(surface, posts), (side_surface, side_posts)| (surface + side_surface, posts + side_posts))
}

/// Stream executable Post geometries into the caller’s work budget.
/// Coverage is indexed by side > 0 and is returned only after a complete scan.
fn visit_posts(
    inputs: &ControlInputs<'_>, model: &Model, occupied: [bool; 2],
    work: &mut dyn SolverWork,
    mut visit: impl FnMut(Candidate, &mut dyn SolverWork) -> Result<()>,
) -> Result<[bool; 2]> {
    // Index by side > 0, matching the working-order side table.
    let mut complete = [true; 2];
    for side in [1_i8, -1] {
        let index = usize::from(side > 0);
        if occupied[index] { continue; }
        complete[index] = visit_post_rows(inputs, model, side, false, false, None, work, &mut |row, work| {
            for lots in row.minimum..=row.max_lots {
                row.visit_lots(inputs, lots, work, &mut visit)?;
            }
            Ok(true)
        })?.complete;
    }
    Ok(complete)
}

/// Admit the quantity search before allocating its plans. The bound includes
/// vector growth while the existing allocation is still live, one command per
/// plan, and formatting storage for three signed 64-bit decimal integers.
fn admit_candidate_batch(work: &mut dyn SolverWork, retained: usize, additional: usize) -> Result<()> {
    work.charge(additional)?;
    let capacity = retained.saturating_add(additional);
    const LABEL_BYTES: usize = "amend-".len() + 3 * "-9223372036854775808".len() + 2;
    reserve_solver_buffers(work, &[
        (capacity, std::mem::size_of::<[Candidate; 2]>()),
        (additional, std::mem::size_of::<Command>()),
        (additional, std::mem::size_of::<[u8; 2 * LABEL_BYTES]>()),
    ])
}

fn reserve_candidate_batch(
    work: &mut dyn SolverWork,
    candidates: &mut Vec<Candidate>,
    additional: usize,
) -> Result<()> {
    admit_candidate_batch(work, candidates.len(), additional)?;
    candidates.try_reserve(additional)
        .map_err(|_| "candidate vector allocation failed".into())
}

/// The others' displayed lots at a price: the covered level without the own
/// confirmed quantity resting there. None where the depth is not covered.
pub(crate) fn others_depth_lots(inputs: &ControlInputs<'_>, side: i8, price: i64) -> Option<i64> {
    let price_atoms = price.checked_mul(inputs.tick_atoms)?;
    let level = super::execution::covered_depth_lots(inputs.book, side, price_atoms, inputs.lot_atoms)?;
    let own: i64 = inputs.orders.iter().filter(|order| order.resting && order.side == side && order.price_ticks == price)
        .map(|order| order.remaining_lots).sum();
    Some((level - own).max(0))
}

/// The public review of one reference publication cut (#407 K5): the first
/// arrival law at the cut with no own order, shared by every inventory's
/// Wait law and every quote's cycle.
pub(crate) fn reference_review(
    inputs: &ControlInputs<'_>,
    model: &Model,
    continuation: &LocalContinuation,
    review_end_ns: u64,
    work: &mut dyn SolverWork,
) -> Result<kernel::InventoryReview> {
    let horizon_seconds = review_end_ns.checked_sub(inputs.now_ns).filter(|&duration| duration > 0)
        .ok_or("reference review deadline precedes its source")? as f64 / 1e9;
    let probe = KernelInput {
        now_ns: inputs.now_ns,
        law: &model.market,
        execution: &model.execution,
        memory_h: &inputs.memory_h,
        features: &inputs.features,
        touch: inputs.touch.clone(),
        // The reference state has no working order and no pending command.
        horizon_seconds,
        money_per_lot_tick: inputs.money_per_lot_tick,
        mark_variation: continuation.mark_variation()?,
        price_response: continuation.price_response(),
    };
    kernel::InventoryReview::new(&probe, continuation.operating_end_ns, review_end_ns, work)
}

/// The reference quotes of `candidates` from `lots` of inventory (#407 K5):
/// each new Post with its regenerative cycle under the published
/// continuation policy (`kernel::ReferenceCycle`). A quote without a cycle
/// (a missing point law, a price behind its touch) is no reference action
/// and is left out.
pub(crate) fn reference_quotes(
    inputs: &ControlInputs<'_>,
    model: &Model,
    review: &mut kernel::InventoryReview,
    lots: i64,
    candidates: &[&Candidate],
    work: &mut dyn SolverWork,
) -> Result<Vec<super::inventory::ReferenceQuote>> {
    reserve_solver_items::<super::inventory::ReferenceQuote>(work, candidates.len())?;
    let mut quotes = Vec::with_capacity(candidates.len());
    let fee = super::reward::MakerFee::new(inputs.contract, inputs.now_ns)
        .map_err(|reason| format!("Unknown: reference quotes lack a maker fee law: {reason}"))?;
    let mut first_refusal: Option<String> = None;
    for &candidate in candidates {
        let CandidateKind::Post { side, price_ticks, lots: quote_lots } = candidate.kind else {
            return Err("a reference action is a new quote".into());
        };
        work.charge(1)?;
        // The reference has no own order: the lots ahead of a new Post are
        // the others' displayed lots at its price.
        // A refused quote stays in the batch without a cycle: the scan counts
        // it refused (the first reason is logged below).
        let refused = |quotes: &mut Vec<super::inventory::ReferenceQuote>| quotes.push(super::inventory::ReferenceQuote {
            inventory_lots: lots, side, price_ticks, lots: quote_lots, advantage: 0.0, cycle: None,
        });
        let Some(ahead) = others_depth_lots(inputs, side, price_ticks) else {
            first_refusal.get_or_insert_with(|| "Unknown: the reference quote's price has no queue coverage".into());
            refused(&mut quotes);
            continue;
        };
        match review.reference_cycle(
            &model.execution, inputs.contract, side, price_ticks, quote_lots, ahead, lots, &fee, work,
        ) {
            Ok(cycle) => quotes.push(super::inventory::ReferenceQuote {
                inventory_lots: lots, side, price_ticks, lots: quote_lots,
                advantage: 0.0, cycle: Some(std::sync::Arc::new(cycle)),
            }),
            Err(reason) if solver_resource_exhausted(&reason) => return Err(reason),
            Err(reason) => {
                first_refusal.get_or_insert(reason);
                refused(&mut quotes);
            }
        }
    }
    // Quotes refused in a batch are reported (the first reason, once a
    // minute): a batch of several returns only the quotes with a cycle.
    let with_cycle = quotes.iter().filter(|quote| quote.cycle.is_some()).count();
    if let Some(reason) = first_refusal.as_ref().filter(|_| with_cycle < candidates.len()) {
        static LAST_LOG_SECONDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |time| time.as_secs());
        if now.saturating_sub(LAST_LOG_SECONDS.load(std::sync::atomic::Ordering::Relaxed)) >= 60 {
            LAST_LOG_SECONDS.store(now, std::sync::atomic::Ordering::Relaxed);
            eprintln!("inventory reference: {} of {} quotes refused at {lots} lots; first: {reason}",
                candidates.len() - with_cycle, candidates.len());
        }
    }
    // A single quote without a cycle says why.
    match (candidates, first_refusal) {
        ([_], Some(reason)) if with_cycle == 0 => Err(reason),
        _ => Ok(quotes),
    }
}

pub(crate) fn post_candidate(side: i8, price: i64, lots: i64, order_id: u64, command_id: u64) -> Candidate {
    Candidate {
        label: format!("post-{side}-{price}-{lots}"),
        kind: CandidateKind::Post { side, price_ticks: price, lots },
        plan: Plan {
            commands: vec![Command {
                id: command_id,
                after_ack: Vec::new(),
                action: Action::Post {
                    key: OrderKey { id: order_id, generation: 0 },
                    side,
                    price,
                    lots,
                },
            }],
        },
        risk_increasing: true,
        requests: 1,
    }
}

thread_local! {
    /// Compute time a live decision may spend on the calling thread. The host
    /// sets it on its event thread; a decision worker thread leaves it unset
    /// and is bounded only by the review deadline.
    pub static EVENT_THREAD_COMPUTE_BUDGET_NS: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

/// Optimize one executable command against Wait or Keep using one live review.
pub(crate) fn optimize_live_quotes(
    inputs: &ControlInputs<'_>,
    model: &Model,
    control: &super::snapshot::ControlSnapshot,
    latest_review_ns: u64,
    started: std::time::Instant,
    check_solver_resources: fn(usize) -> Result<()>,
    quote_legal: impl Fn(&Plan, u64) -> Result<()>,
    revalue: Option<&CandidateKind>,
    history: Option<&std::sync::Mutex<SurfaceHistory>>,
) -> Result<Decision> {
    let room_ns = latest_review_ns.checked_sub(inputs.now_ns).filter(|elapsed| *elapsed > 0)
        .ok_or("published reference review deadline has elapsed")?;
    // The decision runs on the event thread, which must also renew its writer
    // lease; its compute time is bounded by that host budget as well.
    let budget_ns = EVENT_THREAD_COMPUTE_BUDGET_NS.with(std::cell::Cell::get);
    let mut work = super::inventory::ResourceLimitedWork::new(
        control.active_continuation().inventory_boundary.maximum_solver_work, check_solver_resources, started,
        std::time::Duration::from_nanos(room_ns.min(budget_ns)),
    )?;
    let only_wait = inputs.only_wait_is_admissible()?;
    let duration_ns = room_ns;
    let review_ns = inputs.now_ns + duration_ns;
    work.limit_duration(started, std::time::Duration::from_nanos(duration_ns))?;
    let horizon = duration_ns as f64 / 1e9;
    let working = DesiredState::at_cut(inputs);
    let elapsed_seconds = Interval::new(0.0, horizon)?;
    let mut decision = Decision {
        now_ns: inputs.now_ns,
        model_sha256: model.sha256()?,
        basis_sha256: control.sha256()?,
        evaluated_count: None, omission_count: None,
        evaluated: vec![Evaluated {
            candidate: Candidate {
                label: "keep".into(), kind: CandidateKind::Keep,
                plan: Plan::default(), risk_increasing: false, requests: 0,
            },
            score: Interval::point(0.0), elapsed_seconds, rows: 0,
            command_fill_forecast: None,
            forecast_label: None,
        }],
        baseline: 0, choice: Choice::Baseline, desired_state: Some(working.clone()),
        review_ns, omissions: Vec::new(), horizon_seconds: horizon,
        economic_qualification: EconomicQualification::NotApplicable,
        continuation_affects_choice: false,
        live_scan: None, live_surface: None, outcome_support: None, advantage: None, live_status: None,
        revaluation: None,
    };
    let execute = (|| -> Result<()> {
        // Quantity the ledger has not booked yet and protective
        // reduce-only fills leave the inventory of the cut within a known
        // support: the live scan values every inventory in it. Only an
        // execution with no side or booked part known is Unknown.
        if let Err(reason) = &inputs.unallocated {
            return Err(reason.clone());
        }
        if review_ns >= inputs.funding_review_limit_ns {
            return Err("reference review reaches the Funding or clock validity limit".into());
        }
        let values = &control.inventory_values;
        let check_reachable = |state: &DesiredState| -> Result<()> {
            if state.reachable_inventory_lots.iter().any(|lots| values.lots().binary_search(lots).is_err()) {
                return Err("reachable inventory is outside the published reference lattice".into());
            }
            Ok(())
        };
        check_reachable(&working)?;
        if only_wait {
            return Ok(());
        }
        // Live scoring at the current cut (#407 K7, #485): one point row
        // law of this cut, a price × quantity scan, the published values V
        // and the published queue service law for remainders.
        if let super::snapshot::ContinuationApproximation::LocalReview { queue_law, opportunities, .. } = &control.continuation.approximation {
            return score_live_candidates(
                inputs, model, control, queue_law.as_deref(), opportunities, review_ns, horizon, &working, &mut decision, &mut work,
                &check_reachable, &quote_legal, revalue, history,
            );
        }
        // Only a published SMDP policy values actions (#485). An exact settled
        // flat continuation has none at this cut: wait, and
        // leave a resting order to the independent risk check and protective
        // cancels rather than value it here.
        if inputs.orders.iter().any(|order| order.remaining_lots > 0) {
            return Err("Unknown: no published SMDP policy for a resting order at this cut".into());
        }
        Ok(())
    })();
    if let Err(reason) = execute {
        decision.choice = Choice::Unknown(reason);
        decision.desired_state = None;
    }
    Ok(decision)
}

fn reserve_live_candidate_storage(work: &mut dyn SolverWork, count: usize) -> Result<()> {
    const LABEL_BYTES: usize = 6 + 3 * 20 + 2;
    reserve_solver_buffers(work, &[
        (count, std::mem::size_of::<Candidate>()),
        (count, std::mem::size_of::<Command>()),
        (count, LABEL_BYTES),
    ])
}


/// An own order in the live step: side, price, the queue ahead of it at the
/// cut (final design §6), and the seconds since the cut of the decision that
/// sent its command (zero for a resting order and for a command of this
/// cut).
#[derive(Debug, Clone, Copy)]
struct ScanOrder {
    side: i8,
    price: i64,
    queue: QueueRef,
    age: f64,
}

/// The queue ahead of an order at the cut: a new generation at the back of
/// a level of this many others' lots, or the Core's belief of a resting
/// order (`LiveScan::beliefs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum QueueRef {
    Back(i64),
    Held(usize),
}

/// One order generation of a side through the live step. `slot` keys its
/// cached queue laws and values: a generation in one life has one slot for
/// the whole decision.
#[derive(Debug, Clone, Copy)]
struct Generation {
    slot: u32,
    order: ScanOrder,
    lots: i64,
    life: Life,
}

/// One side of the book through the live step: nothing, one generation in
/// its life, the Post the next decision sends on this side after this cut's
/// command, or the two generations of an amendment (the new one lives where
/// the venue has applied it, the old one while it is in flight).
#[derive(Debug, Clone, Copy)]
enum SideLaw {
    Empty,
    One(Generation),
    /// The Post of the other side that the next decision sends after this
    /// cut's command: not in the book until its own command law says so,
    /// never assumed resting (final design §6/§11). Its generation's life
    /// is `Life::Posted`.
    Following(Generation),
    Amend { new: Generation, old: Generation },
}

impl SideLaw {
    fn generations(&self) -> impl Iterator<Item = Generation> {
        let (first, second) = match *self {
            Self::Empty => (None, None),
            Self::One(generation) | Self::Following(generation) => (Some(generation), None),
            Self::Amend { new, old } => (Some(new), Some(old)),
        };
        first.into_iter().chain(second)
    }

    /// The generation whose quantity a price row scans.
    fn variable(&self) -> Option<Generation> {
        match *self {
            Self::Empty => None,
            Self::One(generation) | Self::Following(generation) => Some(generation),
            Self::Amend { new, .. } => Some(new),
        }
    }

    /// Whether the side's states at a row read a command law.
    fn commanded(&self) -> bool {
        match *self {
            Self::Empty => false,
            Self::One(generation) => generation.life != Life::Resting,
            Self::Following(_) | Self::Amend { .. } => true,
        }
    }
}

/// The mutually exclusive states of one side at a live row: probability,
/// and the generation present with whether it was in the book when the
/// row's event arrived.
type SideStates = [(f64, Option<(Generation, bool)>); 3];

/// One side's marginal at a row, or the evaluated points of its support
/// (`LiveScan::side_states`), without a heap allocation.
#[derive(Clone, Copy)]
struct Marginals {
    states: [SideStates; 4],
    count: usize,
}

impl Marginals {
    fn one(states: SideStates) -> Self {
        Self { states: [states; 4], count: 1 }
    }

    fn as_slice(&self) -> &[SideStates] {
        &self.states[..self.count]
    }

    fn post(generation: Generation, acceptance: Interval) -> Self {
        let at = |accepted: f64, live: f64| [
            (live, Some((generation, true))),
            (accepted - live, Some((generation, false))),
            (1.0 - accepted, None),
        ];
        let low = acceptance.lower;
        let high = acceptance.upper;
        let mut states = [at(low, 0.0); 4];
        let mut count = 0;
        for accepted in [low, high] {
            for live in [0.0, accepted] {
                let candidate = at(accepted, live);
                if !states[..count].iter().any(|state| state[0].0 == live && state[1].0 == accepted - live) {
                    states[count] = candidate;
                    count += 1;
                }
            }
        }
        Self { states, count }
    }
}

/// One order present in a branch of a live row: `lots` remaining of a
/// generation whose cached queue values cover `width` lots (the largest
/// quantity the scan gives the slot), how it lives after the step, and
/// whether it was in the book when the row's event arrived (an accepted
/// Post not yet applied is not: the row's trade cannot reach it).
#[derive(Debug, Clone, Copy)]
struct Present {
    slot: u32,
    /// A generation of the price row being scanned: its cached laws are
    /// dropped when the row ends.
    transient: bool,
    order: ScanOrder,
    lots: i64,
    width: i64,
    life: Life,
    in_row: bool,
}

/// One live action as the scan values it: the side whose quantity ranges
/// over the scan (`lots` of its variable generation), the other side, and
/// the requests the plan sends.
struct ScanAction {
    target: SideLaw,
    lots: std::ops::RangeInclusive<i64>,
    other: SideLaw,
    requests: f64,
    /// A price row of the scan: its variable generation's laws are dropped
    /// at the end of the row.
    transient: bool,
    /// The target is a new order added to a plan that is otherwise the
    /// plan it is compared with (a Post beside what rests or follows): the
    /// action is also valued as its difference from that plan under the
    /// same joint law (`Valued::gain`).
    embedded: bool,
}

/// Lot j of an order's queue law after one live row (`remainder_law`):
/// everything of its queue value that does not depend on the inventory its
/// later fills start from.
#[derive(Debug, Clone, Copy, Default)]
struct RemainderLot {
    /// P(lot j fills after the row).
    fill: f64,
    /// E[price change to that fill; filled], ticks.
    mark: f64,
    /// The remaining time V is read at for that fill is the row's
    /// successor time (V from the row's cache).
    successor: bool,
    /// Where the value strip reads that time (`PointValueStrip::segment`),
    /// found once for every inventory the lot is valued from.
    segment: (usize, f64),
    /// The most `fill`, `mark` and `capital` are off for the thinning of
    /// the answer law whose flight windows they are mixed over (`flight`):
    /// the conditional CDF error (`LiveScan::flight_cdf_error`) times
    /// each payoff's variation over the windows and the unanswered atom.
    command: [f64; 3],
    /// Seconds the lot's margin is held after the row.
    capital: f64,
    /// The policy's Cancel request charged when the order holds lot j as
    /// its last: its probability.
    request: f64,
}

/// The queue law of one (generation, live row, served) and its values by
/// the inventory its later fills start from.
#[derive(Default)]
struct RemainderEntry {
    law: Option<std::rc::Rc<Vec<RemainderLot>>>,
    /// By inventory less the value window's first inventory: [U(ℓ), the
    /// error bound of its reads of V] (`remainder_values`).
    values: Vec<Option<std::rc::Rc<Vec<[f64; 2]>>>>,
}

/// Queue laws and values by index: generation slot, then live row × (the
/// row serves the order).
#[derive(Default)]
struct RemainderCache {
    entries: Vec<Vec<RemainderEntry>>,
}

/// A hasher for the decision's own float-bit keys (FxHash's multiply-rotate
/// mix): no key comes from outside the process, so no flooding defence is
/// needed, and SipHash's cost is not.
#[derive(Default)]
struct MixHasher(u64);

impl std::hash::Hasher for MixHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(u64::from(byte));
        }
    }
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
}

type MixMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<MixHasher>>;

/// The two-sided terms of one other order's later fills against every
/// target lot, as prefix sums a target law reads in O(log ℓ_o) per lot
/// (`LiveScan::two_sided_row`, #407 C, #409): the other order's lots with a
/// positive later fill b_j = P(K_o ≥ j) in decreasing order of b, and per
/// target lot i the sums over the first m of them of
///   [κ⁺, κ⁻, b κ⁺, b κ⁻, w, b w],
/// κ = κ(q + s_t i + s_o j) split by sign and w the error bound of that κ
/// read (its two adjacent value differences, `LiveScan::pair_error`).
///
/// For a target lot with a = P(K_t ≥ i) the joint tail P(K_t ≥ i, K_o ≥ j)
/// of any joint law lies in its Fréchet interval [L_j, U_j] =
/// [max(0, a + b_j − 1), min(a, b_j)]: U_j = a on the m_U lots with b_j > a
/// and b_j on the rest, L_j = a + b_j − 1 on the m_L lots with b_j > 1 − a
/// and 0 on the rest, so every sum over j is two prefix reads:
///   Σ_j U_j x_j = a X(m_U) + [bX(ℓ_o) − bX(m_U)],
///   Σ_j L_j x_j = (a − 1) X(m_L) + bX(m_L).
/// least = Σ_j (L_j κ⁺_j + U_j κ⁻_j) and greatest = Σ_j (U_j κ⁺_j + L_j κ⁻_j):
/// the same terms as taking each lot's own end, in another order of sum.
///
/// The comonotone coupling of K_t and K_o attains every U at once and the
/// antitone coupling every L at once when the b_j and the a_i are tails of
/// the two counts (nonincreasing in the lot); κ_ij is the mixed second
/// difference of the joint cost h(x, y) = Σ_{i≤x, j≤y} κ_ij, so when κ
/// keeps one sign over the orders' rectangle h is Monge and the sums, added
/// over i, are the exact extremes over the couplings. When κ changes sign,
/// or a law's lots are not nested (a row's aggregate fills the first lots
/// now and leaves the later ones), they are a rectangular relaxation: each
/// term takes its own end, and the range encloses every joint law.
struct JointTable {
    /// The other order's law, held so its address (the cache key) is not
    /// reused while the table stands.
    _law: std::rc::Rc<Vec<RemainderLot>>,
    /// b of the lots with b > 0, decreasing.
    fills: Vec<f64>,
    /// Per target lot i − 1, `fills.len() + 1` prefix rows.
    sums: Vec<[f64; 6]>,
    lots: usize,
}

impl JointTable {
    /// `kappa(i, j)` = (κ, w) after target lot i and the other's lot j, both
    /// from 1.
    fn build(
        law: &std::rc::Rc<Vec<RemainderLot>>, other_lots: usize, lots: usize,
        mut kappa: impl FnMut(usize, usize) -> Outcome<(f64, f64)>, work: &mut dyn SolverWork,
    ) -> Outcome<Self> {
        let tails = law.get(..other_lots).ok_or("two-sided row outside its queue laws").numerical()?;
        if tails.iter().any(|lot| !(0.0..=1.0).contains(&lot.fill)) {
            return Err(Unvalued::numerical("Unknown: later fill probability outside [0, 1]"));
        }
        let mut order: Vec<(f64, usize)> = tails.iter().enumerate()
            .filter(|(_, lot)| lot.fill > 0.0).map(|(j, lot)| (lot.fill, j + 1)).collect();
        order.sort_unstable_by(|left, right| right.0.total_cmp(&left.0).then(left.1.cmp(&right.1)));
        let width = order.len() + 1;
        work.charge(lots.saturating_mul(width).saturating_add(width)).spent()?;
        reserve_solver_items::<[f64; 6]>(work, lots.saturating_mul(width)).spent()?;
        reserve_solver_items::<(f64, usize)>(work, 2 * width).spent()?;
        let mut sums = Vec::with_capacity(lots * width);
        for i in 1..=lots {
            let mut prefix = [0.0; 6];
            sums.push(prefix);
            for &(b, j) in &order {
                let (kappa, error) = kappa(i, j)?;
                let (plus, minus) = (kappa.max(0.0), kappa.min(0.0));
                for (sum, term) in prefix.iter_mut().zip([plus, minus, b * plus, b * minus, error, b * error]) {
                    *sum += term;
                }
                sums.push(prefix);
            }
        }
        Ok(Self { _law: std::rc::Rc::clone(law), fills: order.into_iter().map(|(b, _)| b).collect(), sums, lots })
    }

    /// [least, greatest, error] of target lot `i`'s two-sided row with
    /// a = P(K_t ≥ i): the range over every joint law of the two marginals,
    /// and the error bound of its reads of V at the largest joint mass.
    fn bounds(&self, i: usize, a: f64) -> Outcome<[f64; 3]> {
        if !(0.0..=1.0).contains(&a) {
            return Err(Unvalued::numerical("Unknown: later fill probability outside [0, 1]"));
        }
        if i < 1 || i > self.lots {
            return Err(Unvalued::numerical("two-sided row outside its table"));
        }
        let count = self.fills.len();
        if a == 0.0 || count == 0 {
            return Ok([0.0; 3]);
        }
        let row = &self.sums[(i - 1) * (count + 1)..i * (count + 1)];
        let upper = self.fills.partition_point(|&b| b > a);
        let lower = self.fills.partition_point(|&b| b > 1.0 - a);
        let (all, high, low) = (&row[count], &row[upper], &row[lower]);
        let most = |kind: usize| a * high[kind] + (all[kind + 2] - high[kind + 2]);
        let fewest = |kind: usize| (a - 1.0) * low[kind] + low[kind + 2];
        Ok([fewest(0) + most(1), most(0) + fewest(1), a * high[4] + (all[5] - high[5])])
    }
}

/// The published values folded over one order's fills at a live row (#409,
/// `LiveScan::folded_remainder`): the row's aggregate fills k lots of that
/// order with mass m_k and the other side's later fills then start from
/// q + s k, so every read of theirs is Σ_k m_k V(n + s k, t). V is read on
/// one segment of the value strip for every inventory at a time t
/// (`PointValueStrip::segment`), so that mixture is the same read of the
/// folded node rows X̃(n) = Σ_k m_k X(n + s k), which do not depend on the
/// price row being scanned: each is folded once per live row and order and
/// read by every price row of the other side. The error bounds D of the
/// reads and the margin of the gross position fold the same way.
struct Fold {
    /// (s k, m_k) of the fills with positive mass, and Σ m_k.
    masses: Vec<(i64, f64)>,
    total: f64,
    /// X̃ by (node, left limit) and inventory offset from the value window
    /// (NaN: not folded yet).
    rows: std::cell::RefCell<MixMap<(usize, bool), Vec<f64>>>,
    /// D̃ by pair offset (NaN: not folded yet).
    errors: std::cell::RefCell<Vec<f64>>,
    /// Σ_k m_k |X(n + 1 + s k) − X(n + s k)| by (node, left limit) and pair
    /// offset (NaN: not folded yet).
    steps: std::cell::RefCell<MixMap<(usize, bool), Vec<f64>>>,
    /// Σ_k m_k margin(|q + s k| + j) by effective price index, then j.
    capital: std::cell::RefCell<MixMap<usize, Vec<f64>>>,
}

impl Fold {
    /// The fold of F = min(`lots`, K) fills of an order on side `side`,
    /// `tails`[k] = P(K ≥ k) from k = 0: P(F = k) = T_k − T_{k+1} below
    /// `lots` and T_lots at it, each fill moving the inventory by `side`.
    fn of(tails: impl Fn(usize) -> f64, side: i64, lots: i64, work: &mut dyn SolverWork) -> Outcome<Self> {
        let count = usize::try_from(lots).map_err(|_| "negative fold quantity").numerical()?;
        reserve_solver_items::<(i64, f64)>(work, count + 1).spent()?;
        let mut masses = Vec::with_capacity(count + 1);
        for k in 0..=count {
            let mass = if k < count { tails(k) - tails(k + 1) } else { tails(k) }.max(0.0);
            if mass > 0.0 {
                masses.push((side * k as i64, mass));
            }
        }
        Ok(Self {
            total: masses.iter().map(|&(_, mass)| mass).sum(), masses,
            rows: Default::default(), errors: Default::default(), steps: Default::default(), capital: Default::default(),
        })
    }

    /// Σ_k m_k `read`(`lots` + s k).
    fn mix<E>(&self, lots: i64, mut read: impl FnMut(i64) -> std::result::Result<f64, E>) -> std::result::Result<f64, E> {
        let mut value = 0.0;
        for &(shift, mass) in &self.masses {
            value += mass * read(lots + shift)?;
        }
        Ok(value)
    }
}

/// The error bound of an order's later reads of V while the other side's
/// immediate fills F move the inventory they start from (#407 B,
/// `LiveScan::branch`): `reads` = Σ_k P(F = k) e(q + s k), accumulated by
/// the same telescoping as the value, T_k [e(q + s k) − e(q + s (k − 1))]
/// per fill k; and `moved`, what is left of it against the same order's
/// reads without those fills, e(q) with weight one: the mass P(F = 0)
/// reads the same differences from the same inventory with the same weight
/// in both and cancels, every other mass reads different inventories and
/// counts both,
///   Σ_{k≥1} P(F = k) [e(q + s k) + e(q)] = reads − e(q) (1 − 2 T_1).
#[derive(Clone, Copy)]
struct Shifted {
    at_cut: f64,
    last: f64,
    first_tail: f64,
    mixed: f64,
}

impl Shifted {
    fn new(at_cut: f64, first_tail: f64) -> Self {
        Self { at_cut, last: at_cut, first_tail, mixed: at_cut }
    }

    /// Fill k with tail T_k > 0 and the error e(q + s k).
    fn fill(&mut self, tail: f64, error: f64) {
        self.mixed += tail * (error - self.last);
        self.last = error;
    }

    fn reads(&self) -> f64 {
        self.mixed.max(0.0)
    }

    fn moved(&self) -> f64 {
        let reads = self.reads();
        (reads - self.at_cut * (1.0 - 2.0 * self.first_tail)).clamp(0.0, reads + self.at_cut)
    }
}

/// Values by position x from 0 and whether each was read.
#[derive(Default)]
struct Dense<T> {
    values: Vec<T>,
    read: Vec<bool>,
}

/// The shared point facts of one live decision (#407 K7): the public rows
/// of this cut under the point conditional law, the published queue service
/// law and its continuation, the published values V on the decision's
/// inventory and time window, the point command laws and their nodes at
/// every row, and the operating weights. Every action and every quantity is
/// valued from these: a queue law is built once per order and row, and all
/// the quantities of a price row follow from one prefix pass per live row.


/// Why a candidate has no value at a cut (R3 §11). Each cause has its own
/// state label: a candidate left out for one is never reported under
/// another, and none of them is a candidate without an advantage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// A law the candidate reads has no point or support at this cut
    /// (`LiveStatus::model_unidentified`).
    Model,
    /// A published table ends before a read of the candidate: the value
    /// window, the held queue continuation, the in-flight windows, the
    /// covered book (`LiveStatus::search_incomplete`).
    Coverage,
    /// The arithmetic of the valuation left its domain: a value that is
    /// not finite, an index or a quantity out of range
    /// (`LiveStatus::numerical_unresolved`).
    Numerical,
    /// The decision's time or memory ended (`LiveScanCoverage::budget_ended`).
    Budget,
}

/// A candidate left without a value: the cause and its words.
#[derive(Debug, Clone)]
struct Unvalued {
    cause: Cause,
    reason: String,
}

impl Unvalued {
    fn model(reason: impl Into<String>) -> Self {
        Self { cause: Cause::Model, reason: reason.into() }
    }

    fn coverage(reason: impl Into<String>) -> Self {
        Self { cause: Cause::Coverage, reason: reason.into() }
    }

    fn numerical(reason: impl Into<String>) -> Self {
        Self { cause: Cause::Numerical, reason: reason.into() }
    }
}

impl From<Unvalued> for String {
    fn from(unvalued: Unvalued) -> Self {
        unvalued.reason
    }
}

/// A step of a live valuation. No conversion from a bare reason exists:
/// every failure states its cause where it arises (`Caused`).
type Outcome<T> = std::result::Result<T, Unvalued>;

/// The cause of a failure, stated at the call that can fail.
trait Caused<T> {
    fn model(self) -> Outcome<T>;
    fn coverage(self) -> Outcome<T>;
    fn numerical(self) -> Outcome<T>;
    /// A charge or reservation against the decision's budget: the budget
    /// ended (`solver_resource_exhausted`), otherwise its arithmetic.
    fn spent(self) -> Outcome<T>;
    /// A law computed on the decision's budget: the budget ended,
    /// otherwise the law has no value at this cut.
    fn lawful(self) -> Outcome<T>;
}

impl<T, E: Into<String>> Caused<T> for std::result::Result<T, E> {
    fn model(self) -> Outcome<T> {
        self.map_err(Unvalued::model)
    }

    fn coverage(self) -> Outcome<T> {
        self.map_err(Unvalued::coverage)
    }

    fn numerical(self) -> Outcome<T> {
        self.map_err(Unvalued::numerical)
    }

    fn spent(self) -> Outcome<T> {
        self.map_err(|reason| {
            let reason = reason.into();
            let cause = if solver_resource_exhausted(&reason) { Cause::Budget } else { Cause::Numerical };
            Unvalued { cause, reason }
        })
    }

    fn lawful(self) -> Outcome<T> {
        self.map_err(|reason| {
            let reason = reason.into();
            let cause = if solver_resource_exhausted(&reason) { Cause::Budget } else { Cause::Model };
            Unvalued { cause, reason }
        })
    }
}

struct LiveScan<'a> {
    review: &'a kernel::InventoryReview,
    rows: Vec<kernel::LivePointRow>,
    /// The published queue continuation: the continuation policy of every
    /// order remainder to the no-order state.
    continuation: std::sync::Arc<kernel::QueueContinuationLaw>,
    /// The point quantity law of each aggregate-trade channel.
    pmfs: Vec<kernel::ServicePmf>,
    values: super::inventory::PointValueStrip<'a>,
    /// The point command laws, and the node of every command sent at this
    /// cut at every row (`kernel::InventoryReview::command_nodes`). New
    /// Posts construct their support without a point command node.
    clock: super::fill::CommandClock<'a>,
    nodes: kernel::CommandNodes,
    /// The nodes of each command in flight at the cut, by its age's bits
    /// (`kernel::InventoryReview::command_nodes_at_age`).
    aged: Vec<(u64, kernel::CommandNodes)>,
    /// The rejection share of a Post sent at this cut at each end of its
    /// support (`fill::post_rejection_support`): equal ends for a point.
    rejection_ends: [f64; 2],
    /// The bound on the expected time a refused new Post's receipt comes
    /// after the review (`kernel::InventoryReview::post_refusal_tail_seconds`),
    /// once per decision.
    refusal_tail: std::cell::OnceCell<Outcome<f64>>,
    contract: &'a crate::contracts::Contract,
    touch: Touch,
    /// The inventory at the cut under valuation: one point of the support
    /// of the unbooked and protective fills (`ControlInputs::unallocated`).
    inventory: std::cell::Cell<i64>,
    money_per_lot_tick: f64,
    fee: super::reward::MakerFee,
    risk_weight: f64,
    request_weight: f64,
    capital_weight: f64,
    remaining: f64,
    /// Σ_r π_r τ_r: the step's expected duration, the same for every action.
    expected_seconds: f64,
    /// The released law of the queue ahead leaving without a trade.
    removal: Option<&'a super::model::QueueRemovalLaw>,
    /// The Core's queue beliefs of the resting orders (`QueueRef::Held`),
    /// with the others' displayed lots of each one's level at the cut (None
    /// where neither the book nor its track covers it).
    beliefs: Vec<(super::execution::QueueBelief, Option<i64>)>,
    /// The exact queue law of an order at a time after the cut, by (queue,
    /// side, seconds, under the base law: `queue_under`).
    queues: std::cell::RefCell<MixMap<(QueueRef, i8, u64, bool), std::rc::Rc<kernel::QueueLaw>>>,
    /// [T_k, I_k] by (channel, queue, side, seconds, under the base law).
    tails: std::cell::RefCell<MixMap<(usize, QueueRef, i8, u64, bool), std::rc::Rc<[[f64; 2]]>>>,
    /// The released private residual of the fill-conditional price change.
    fill_residual: &'a super::model::FillPriceResidualLaw,
    /// By (life, seconds since the command): `flight`.
    flights: std::cell::RefCell<MixMap<(u8, u64), std::rc::Rc<kernel::InFlight>>>,
    /// The continuation lot at position x of a side, unserved (`lot`) or
    /// after an aggregate of a channel that did not fill it (`lot_after`
    /// with no carried change): by (side, channel or usize::MAX, x). Every
    /// row, generation and quantity of the decision reads the same few
    /// positions; the carried change is linear and added by the reader.
    /// Dense by x from 0, with the positions already read.
    lots: std::cell::RefCell<MixMap<(i8, usize), Dense<kernel::ContinuationLot>>>,
    /// `flown` with no carried or row price change, by (flight, side,
    /// channel or usize::MAX), dense by x: the flight is one of `flights`,
    /// the same Rc for the whole decision.
    flowns: std::cell::RefCell<MixMap<(usize, i8, usize), Dense<[f64; 4]>>>,
    /// M̃ at the cut (`InventoryReview::point_reference_ticks`).
    reference_ticks: f64,
    /// Point margin money by max(price, Mark tick) − Mark tick, then gross
    /// lots: every price at or below the Mark tick margins at the Mark.
    capital: std::cell::RefCell<Vec<Vec<f64>>>,
    mark_tick: i64,
    /// The first inventory of the value window: values by inventory are
    /// indexed from it.
    value_base: i64,
    /// V at each live row's successor time t − τ_r, by row and inventory
    /// offset (NaN: not read yet): every action and price row reads the
    /// same few values.
    row_values: std::cell::RefCell<Vec<Vec<f64>>>,
    /// κ of `curvature` by row and inventory offset (NaN: not read yet).
    curvatures: std::cell::RefCell<Vec<Vec<f64>>>,
    /// Queue laws and values of the decision's fixed generations (0) and of
    /// the price row being scanned (1).
    remainders: [std::cell::RefCell<RemainderCache>; 2],
    /// `two_sided_row` by (row, target side, other law, inventory, other
    /// lots), for the other order of a fixed generation (0) and of the
    /// price row being scanned (1): every price row on the target side
    /// reads the same other order's table.
    joints: [std::cell::RefCell<MixMap<(usize, i8, usize, i64, i64), std::rc::Rc<JointTable>>>; 2],
    /// `Fold` by (row, the served order's slot, its lots, inventory).
    folds: std::cell::RefCell<MixMap<(usize, u32, i64, i64), std::rc::Rc<Fold>>>,
    /// D_k of each adjacent pair (value_base + k, value_base + k + 1) of
    /// the value window (`PointValueStrip::step_error`): the bound on every
    /// computation error of that value difference read anywhere in the
    /// decision's time window.
    steps: Vec<f64>,
    /// Every pair of `steps` is a certified bound (`PointValueStrip::
    /// proved_step_error`); otherwise they are the strip's empirical
    /// estimates (R3 §9: "经验误差估计与严格证书分别发布", "未认证读数不得
    /// 冒充严格优势"): an advantage beyond them is positive, and one below
    /// them negative, by that estimate only.
    certified: bool,
    /// The largest statistical part of the command-law errors any read of
    /// this decision met (`fill::conditional_share_parts`, the resolution
    /// of the answer laws' evidence): the prediction error of the
    /// identified model, not in ε. A winner chosen beside a positive one
    /// has no proven ranking (R3 §11).
    statistical: std::cell::Cell<f64>,
}

impl LiveScan<'_> {
    /// The queue ahead of `order` `seconds` after the cut, exact on whole
    /// lots: with a ahead among the L others of its level, every lot ahead
    /// at the cut has left without a trade by then with probability
    /// 1 − e^{−r(a)t}, r the released rate of a lot ahead
    /// (`QueueRemovalLaw::ahead_rate`), each atom a becoming
    /// Binomial(a, e^{−r(a)t}) (final design §6: removals first, then the
    /// service of the event). A new order joins the back: its level is
    /// what is ahead of it.
    fn queue_at(&self, order: &ScanOrder, seconds: f64, work: &mut dyn SolverWork) -> Outcome<std::rc::Rc<kernel::QueueLaw>> {
        self.queue_under(order, seconds, false, work)
    }

    /// `queue_at` under the released law, or under its base law (`base`):
    /// the public removal rate at the uniform allocation, odds 1.
    fn queue_under(
        &self, order: &ScanOrder, seconds: f64, base: bool, work: &mut dyn SolverWork,
    ) -> Outcome<std::rc::Rc<kernel::QueueLaw>> {
        let key = (order.queue, order.side, seconds.to_bits(), base);
        if let Some(law) = self.queues.borrow().get(&key) {
            return Ok(std::rc::Rc::clone(law));
        }
        let removal = self.removal.ok_or("Unknown: no released law of the queue ahead leaving without a trade").model()?;
        if !(seconds.is_finite() && seconds >= 0.0) {
            return Err(Unvalued::numerical("Unknown: queue removal over the row is not finite"));
        }
        let (belief, level) = match order.queue {
            QueueRef::Back(lots) => (super::execution::QueueBelief::point(lots), lots),
            QueueRef::Held(index) => {
                let (belief, level) = self.beliefs.get(index).ok_or("queue belief outside the scan").numerical()?;
                (belief.clone(), level.ok_or("Unknown: the level of a resting order is not covered").coverage()?)
            }
        };
        let rate = |ahead: i64| if base {
            removal.per_lot_second[usize::from(order.side < 0)]
        } else {
            removal.ahead_rate(order.side, ahead, level)
        };
        let thinned = belief.thinned(|ahead| (-rate(ahead) * seconds).exp());
        work.charge(thinned.atoms().len().saturating_mul(2).saturating_add(belief.atoms().len())).spent()?;
        reserve_solver_items::<f64>(work, thinned.atoms().len().saturating_mul(4)).spent()?;
        let law = std::rc::Rc::new(kernel::QueueLaw::new(&thinned));
        self.queues.borrow_mut().insert(key, std::rc::Rc::clone(&law));
        Ok(law)
    }

    /// [T_k, I_k] for k = 0..=lots (at least) on the live measure `measure`,
    /// with A_t the order's exact queue ahead `seconds` after the cut:
    /// T_k = P(S ≥ A_t + k) (T_0 = 1) and I_k = E[d(S) + ḡ(S)e; S ≥ A_t + k]
    /// (I_0 over every S), both from the one joint law of the trade's
    /// service quantity, its marks and its touch outcome, over the same
    /// atoms of A_t (`kernel::ServicePmf::expected_tails`, #407 K1/K2).
    /// Shared by every action and quantity of the decision.
    fn tails(&self, measure: usize, order: &ScanOrder, seconds: f64, lots: i64, work: &mut dyn SolverWork) -> Outcome<std::rc::Rc<[[f64; 2]]>> {
        self.tails_under(measure, order, seconds, lots, false, work)
    }

    /// `tails` under the released law, or under its base law (`base`).
    fn tails_under(
        &self, measure: usize, order: &ScanOrder, seconds: f64, lots: i64, base: bool, work: &mut dyn SolverWork,
    ) -> Outcome<std::rc::Rc<[[f64; 2]]>> {
        let lots = usize::try_from(lots).map_err(|_| "negative point service quantity").numerical()?;
        let key = (measure, order.queue, order.side, seconds.to_bits(), base);
        if let Some(tails) = self.tails.borrow().get(&key).filter(|tails| tails.len() > lots) {
            return Ok(std::rc::Rc::clone(tails));
        }
        let queue = self.queue_under(order, seconds, base, work)?;
        let (service, marks) = (self.review.service_pmf(measure).model()?, self.review.impact_pmf(measure).model()?);
        work.charge(lots.saturating_add(1).saturating_mul(service.work().saturating_mul(2))
            .saturating_add(queue.len().saturating_mul(2))).spent()?;
        reserve_solver_items::<[f64; 2]>(work, lots + 1).spent()?;
        let (reached, changes) = (service.expected_tails(&queue, lots), marks.expected_tails(&queue, lots));
        let mut tails = Vec::with_capacity(lots + 1);
        tails.push([1.0, marks.tail(0)]);
        for k in 1..=lots {
            tails.push([reached[k].clamp(0.0, 1.0), changes[k]]);
        }
        let tails: std::rc::Rc<[[f64; 2]]> = tails.into();
        self.tails.borrow_mut().insert(key, std::rc::Rc::clone(&tails));
        Ok(tails)
    }

    /// C_k = E[ΔM̃ · 1{S ≥ A_t + k}] of a trade row (#407 K4): I_k + k_row·T_k,
    /// ticks, from the row's `carried_ticks` and the channel's [T_k, I_k].
    fn reached_change(carried_ticks: f64, tail: [f64; 2]) -> f64 {
        tail[1] + carried_ticks * tail[0]
    }

    /// Point margin money of `gross` lots quoted up to `price`.
    fn capital_money(&self, price: i64, gross: u64) -> Outcome<f64> {
        let gross = usize::try_from(gross).map_err(|_| "capital quantity overflow").numerical()?;
        let effective = price.max(self.mark_tick);
        let index = usize::try_from(effective - self.mark_tick).map_err(|_| "capital price overflow").numerical()?;
        let mut capital = self.capital.borrow_mut();
        if capital.len() <= index {
            capital.resize_with(index + 1, Vec::new);
        }
        let row = &mut capital[index];
        while row.len() <= gross {
            row.push(kernel::point_capital_money(self.contract, self.touch.margin_mark_atoms, effective, row.len() as u64).numerical()?);
        }
        Ok(row[gross])
    }

    /// e = s u (M̃ + ε_s − p) − fee(p): the value of one lot filled at the
    /// order's price against the cut's prediction price with the private
    /// residual ε_s of the price change given a fill on its side
    /// (`model::FillPriceResidualLaw`, zero without matured labels), less the
    /// signed per-lot Maker fee (`reward::MakerFee`, the reference rows' own
    /// fee).
    fn edge(&self, order: &ScanOrder) -> Outcome<f64> {
        let fee = self.fee_per_lot(order.price)?;
        Ok(f64::from(order.side) * self.money_per_lot_tick
            * (self.reference_ticks + self.fill_residual.of_side(order.side) - order.price as f64) - fee)
    }

    /// Signed Maker fee of one lot filled at `price` (`reward::MakerFee`).
    fn fee_per_lot(&self, price: i64) -> Outcome<f64> {
        self.fee.per_lot(price).ok_or_else(|| Unvalued::numerical("Unknown: Maker fee has no exact value at this price"))
    }

    /// The point fill moments of the side law `target` with `lots` on its
    /// variable generation through the live step, at the end of the outcome
    /// support under valuation, under the released law or under its base
    /// law (`base`: removal odds 1 and no private fill-conditional price
    /// residual), with E[Σ_k ΔM̃·1{lot k filled}]: Σ_k C_k (`reached_change`)
    /// plus the residual per filled lot. Each generation in the book at a
    /// row weighs by its mass there (`side_states`).
    fn forecast_under(&self, target: &SideLaw, lots: i64, base: bool, work: &mut dyn SolverWork) -> Outcome<(FillMoments, f64)> {
        let variable = target.variable().map(|generation| generation.slot);
        let (mut fill, mut expected, mut squared, mut change) = (0.0, 0.0, 0.0, 0.0);
        for (index, row) in self.rows.iter().enumerate() {
            if row.aggressor.zip(row.measure).is_none() { continue; }
            let states = self.side_states(target, index)?;
            let [states] = states.as_slice() else {
                return Err(Unvalued::model("fill support does not identify a point prediction"));
            };
            for &(mass, state) in states {
                let Some((generation, in_row)) = state.filter(|_| mass > 0.0) else { continue };
                let quantity = if Some(generation.slot) == variable { lots } else { generation.lots };
                let present = Self::present(&generation, quantity, in_row, false);
                let Some(measure) = self.serves(row, &present) else { continue };
                let tails = self.tails_under(measure, &generation.order, row.elapsed_seconds, quantity, base, work)?;
                let residual = if base { 0.0 } else { self.fill_residual.of_side(generation.order.side) };
                let weight = row.probability * mass;
                fill += weight * tails[1][0];
                for k in 1..=quantity as usize {
                    expected += weight * tails[k][0];
                    squared += weight * (2 * k - 1) as f64 * tails[k][0];
                    change += weight * (Self::reached_change(row.carried_ticks, tails[k]) + residual * tails[k][0]);
                }
            }
        }
        Ok((FillMoments {
            probability: Interval::point(fill.clamp(0.0, 1.0)), lots: Interval::point(expected), lots_squared: Interval::point(squared),
        }, change))
    }

    /// What a decision's fill forecast is measured against (final design
    /// §12, #409 M4): the same moments under the base law, the price change
    /// the filled lots carry under each, M̃ at the cut, the fee per lot the
    /// valuation charged, and the resting order on the other side. At the
    /// booked inventory and the first end of the outcome support.
    fn forecast_label(
        &self, order_id: Option<u64>, target: &SideLaw, lots: i64, other: Option<(u64, Generation)>, work: &mut dyn SolverWork,
    ) -> Outcome<Option<ForecastLabel>> {
        let Some(generation) = target.variable() else { return Ok(None) };
        let (_, lot_change_ticks) = self.forecast_under(target, lots, false, work)?;
        let (base, base_lot_change_ticks) = self.forecast_under(target, lots, true, work)?;
        let other_side = match other.filter(|(_, other)| other.order.side == -generation.order.side) {
            Some((other_id, other)) => {
                let (moments, _) = self.forecast_under(&SideLaw::One(other), other.lots, false, work)?;
                // One aggressor per row reaches one side only: the step's
                // joint is zero.
                Some(OtherSideForecast {
                    order_id: other_id, probability: moments.probability.lower, lots: moments.lots.lower,
                    joint_probability: 0.0, joint_lots: 0.0,
                })
            }
            None => None,
        };
        Ok(Some(ForecastLabel {
            order_id,
            side: generation.order.side,
            price_ticks: generation.order.price,
            lots,
            base,
            lot_change_ticks,
            base_lot_change_ticks,
            reference_ticks: self.reference_ticks,
            fee_money_per_lot: self.fee_per_lot(generation.order.price)?,
            other_side,
        }))
    }

    /// The command node of a generation of this life at live row `index`,
    /// its command sent `age` seconds before the cut.
    fn node(&self, life: Life, age: f64, index: usize) -> Outcome<super::fill::Standing> {
        if age > 0.0 {
            let nodes = self.aged.iter().find(|(bits, _)| *bits == age.to_bits())
                .ok_or("command age without its nodes").numerical()?;
            return nodes.1.standing(life, index).model();
        }
        self.nodes.standing(life, index).model()
    }

    fn new_post_acceptance(&self, index: usize) -> Outcome<Interval> {
        let probability = self.rows[index].probability;
        // Fréchet bounds on acceptance intersected with this row.
        Interval::new(
            ((probability - self.rejection_ends[1]) / probability).max(0.0),
            ((1.0 - self.rejection_ends[0]) / probability).min(1.0),
        ).numerical()
    }

    /// The states of one side at live row `index`, as one marginal, or as
    /// the ends of its support when it is not determined: a following Post
    /// is sent at the next decision, whose lag after this cut has no
    /// published law. Its in-book mass can range from zero to its entire
    /// accepted mass, since an effect can precede its receipt.
    fn side_states(&self, side: &SideLaw, index: usize) -> Outcome<Marginals> {
        let none = (0.0, None);
        Ok(match *side {
            SideLaw::Empty => Marginals::one([(1.0, None), none, none]),
            SideLaw::One(generation) if generation.life == Life::Posted && generation.order.age == 0.0 => {
                Marginals::post(generation, self.new_post_acceptance(index)?)
            }
            SideLaw::One(generation) => {
                let node = self.node(generation.life, generation.order.age, index)?;
                if generation.life == Life::Posted {
                    Marginals::post(generation, Interval::point(node.live + node.pending))
                } else {
                    Marginals::one([
                        (node.live, Some((generation, true))),
                        (node.pending, Some((generation, false))),
                        (node.gone, None),
                    ])
                }
            }
            SideLaw::Following(generation) => {
                // In the book at the row, accepted but not yet there (it
                // rests from the row's end), or rejected.
                Marginals::post(generation, self.new_post_acceptance(index)?)
            }
            SideLaw::Amend { new, old } => {
                // Applied (the new generation), in flight or refused (the
                // old one), or terminated by the venue.
                let node = self.node(Life::Amended, new.order.age, index)?;
                Marginals::one([(node.live, Some((new, true))), (node.pending, Some((old, true))), (node.gone, None)])
            }
        })
    }

    fn value(&self, lots: i64, remaining: f64) -> Outcome<f64> {
        self.values.value(lots, remaining).coverage()
    }

    /// The most a share of this side's states at a row can be off for the
    /// thinning of the answer laws it is read from (R3 §4/K2, `fill::
    /// CommandClock::share_error`): the law's published discretization for
    /// a command sent at this cut, its conditional form for a command
    /// already in flight. A Post sent at this cut or following it reads no
    /// thinned law: its acceptance is the rejection support and its share
    /// in the book ranges from nothing to all of it (`Marginals::post`), so
    /// the whole support of its masses is already in the value's range.
    /// [numerical, statistical]: the thinning of the published tables, in
    /// ε, and the resolution of their evidence, which only leaves the
    /// ranking unproven (`statistical`).
    fn side_discretization(&self, side: &SideLaw) -> Outcome<[f64; 2]> {
        let parts = match *side {
            SideLaw::Empty | SideLaw::Following(_) => [0.0; 2],
            SideLaw::One(generation) => match generation.life {
                Life::Resting => [0.0; 2],
                Life::Posted if generation.order.age == 0.0 => [0.0; 2],
                life => self.clock.share_error(life, generation.order.age).model()?,
            },
            SideLaw::Amend { new, .. } => self.clock.share_error(Life::Amended, new.order.age).model()?,
        };
        self.statistical.set(self.statistical.get().max(parts[1]));
        Ok(parts)
    }

    /// Uniform conditional CDF error from thinning of this flight's clock.
    /// The statistical comparison only informs ranking.
    fn flight_cdf_error(&self, flight: &kernel::InFlight, life: Life) -> Outcome<f64> {
        let [thinning, resolution] = self.clock.flight_discretization(life).model()?;
        let [moved, unsure] = super::fill::conditional_share_parts(flight.alive, thinning, resolution);
        self.statistical.set(self.statistical.get().max(unsure));
        Ok(moved)
    }

    /// V(lots, t) on the segment of t (`PointValueStrip::value`'s own read).
    fn value_on(&self, (node, share): (usize, f64), lots: i64) -> Outcome<f64> {
        let left = self.values.node_value(node, lots, false).coverage()?;
        if share == 0.0 {
            return Ok(left);
        }
        Ok(left + share * (self.values.node_value(node + 1, lots, true).coverage()? - left))
    }

    /// V(lots, t − τ_r) at live row `index`'s successor time.
    fn row_value(&self, index: usize, lots: i64) -> Outcome<f64> {
        let offset = usize::try_from(lots - self.value_base).map_err(|_| "Unknown: inventory outside the decision's value window").coverage()?;
        if let Some(&value) = self.row_values.borrow().get(index).and_then(|values| values.get(offset)).filter(|value| !value.is_nan()) {
            return Ok(value);
        }
        let row = self.rows.get(index).ok_or("live row index outside the review").numerical()?;
        let value = self.value(lots, self.remaining - row.elapsed_seconds)?;
        let mut values = self.row_values.borrow_mut();
        if values.len() <= index {
            values.resize_with(self.rows.len(), Vec::new);
        }
        let values = &mut values[index];
        if values.len() <= offset {
            values.resize(offset + 1, f64::NAN);
        }
        values[offset] = value;
        Ok(value)
    }

    /// κ(n) = 2V(n) − V(n − 1) − V(n + 1) at live row `index`'s successor time.
    fn curvature(&self, index: usize, lots: i64) -> Outcome<f64> {
        let offset = usize::try_from(lots - self.value_base).map_err(|_| "Unknown: inventory outside the decision's value window").coverage()?;
        if let Some(&value) = self.curvatures.borrow().get(index).and_then(|values| values.get(offset)).filter(|value| !value.is_nan()) {
            return Ok(value);
        }
        let value = 2.0 * self.row_value(index, lots)? - self.row_value(index, lots - 1)? - self.row_value(index, lots + 1)?;
        let mut values = self.curvatures.borrow_mut();
        if values.len() <= index {
            values.resize_with(self.rows.len(), Vec::new);
        }
        let values = &mut values[index];
        if values.len() <= offset {
            values.resize(offset + 1, f64::NAN);
        }
        values[offset] = value;
        Ok(value)
    }

    /// D of the adjacent pair (`low`, `low` + 1): the bound on the error of
    /// V(low + 1, t) − V(low, t) read at any time of the decision's window
    /// (`steps`).
    fn pair_error(&self, low: i64) -> Outcome<f64> {
        usize::try_from(low - self.value_base).ok().and_then(|pair| self.steps.get(pair)).copied()
            .ok_or_else(|| Unvalued::coverage("Unknown: inventory outside the decision's value window"))
    }

    fn at_or_inside(side: i8, price: i64, bid: i64, ask: i64) -> bool {
        if side > 0 { price >= bid } else { price <= ask }
    }

    /// The channel of the row's aggregate trade when it reaches `order`: an
    /// order in the book on side −aggressor at or inside the cut touch.
    fn serves(&self, row: &kernel::LivePointRow, order: &Present) -> Option<usize> {
        let (aggressor, measure) = row.aggressor.zip(row.measure)?;
        (order.in_row && order.lots > 0 && order.order.side == -aggressor
            && Self::at_or_inside(order.order.side, order.order.price, self.touch.bid_ticks, self.touch.ask_ticks))
            .then_some(measure)
    }

    /// The exposure of an order of this life that is still live `elapsed`
    /// seconds after its command, as a mixture of the published in-flight
    /// windows (`QueueContinuationLaw::in_flight`).
    fn flight(&self, life: Life, elapsed: f64, work: &mut dyn SolverWork) -> Outcome<std::rc::Rc<kernel::InFlight>> {
        let key = (life as u8, elapsed.to_bits());
        if let Some(flight) = self.flights.borrow().get(&key) {
            return Ok(std::rc::Rc::clone(flight));
        }
        let knots = self.clock.in_flight_knots().model()?;
        // One binary-searched node per knot (`CommandClock::standing`).
        let search = (usize::BITS - self.clock.points().leading_zeros()) as usize + 1;
        work.charge(knots.len().saturating_mul(search.saturating_mul(3))).spent()?;
        // Each failure under its own cause: the answer law has no point at
        // a time (the model's), its survival at the age is no probability
        // (the arithmetic's), or it outlasts the published windows (their
        // coverage).
        let alive = |seconds: f64| self.clock.standing(life, 0.0, seconds).map(|node| node.live);
        let start = alive(elapsed).model()?;
        if !(0.0..=1.0).contains(&start) {
            return Err(Unvalued::numerical("Unknown: the command answer law's survival is not a probability"));
        }
        if start == 0.0 {
            return Err(Unvalued::model("Unknown: the published command clock has no conditional law at this age"));
        }
        let lawless = std::cell::Cell::new(false);
        let flight = std::rc::Rc::new(self.continuation.in_flight(
            &knots, &|seconds| alive(seconds).inspect_err(|_| lawless.set(true)), elapsed,
        ).map_err(|reason| if lawless.get() { Unvalued::model(reason) } else { Unvalued::coverage(reason) })?);
        self.flights.borrow_mut().insert(key, std::rc::Rc::clone(&flight));
        Ok(flight)
    }

    /// Σ_a w_a `flown_raw`(a + j) for every atom (a, w_a) of `atoms` and
    /// j = 1..=`width` (`width` 0: the sum at x = a), from `flowns`:
    /// element j − 1 (or 0). The reader adds the row's change: the carried
    /// change of a served row, or the row's own price change of an unserved
    /// one, moves every filled lot's mark by as much.
    fn flown_range(
        &self, side: i8, flight: &kernel::InFlight, served: Option<usize>, atoms: &[(i64, f64)], width: usize,
        work: &mut dyn SolverWork,
    ) -> Outcome<Vec<[f64; 4]>> {
        let key = (flight as *const kernel::InFlight as usize, side, served.unwrap_or(usize::MAX));
        let mut dense = self.flowns.borrow_mut().remove(&key).unwrap_or_default();
        let filled = Self::fill_dense(&mut dense, atoms, width, |x, work| self.flown_raw(side, flight, x, served, work), work);
        // The variation of a mixture over the queue's atoms is at most the
        // mixture of the variations.
        let out = filled.map(|()| Self::read_dense(&dense, atoms, width, |acc: &mut [f64; 4], at, weight| {
            for (sum, term) in acc.iter_mut().zip(at) {
                *sum += weight * term;
            }
        }));
        self.flowns.borrow_mut().insert(key, dense);
        out
    }

    /// Fill `dense` at x = a + j over the atoms and j (`flown_range`).
    fn fill_dense<T: Copy + Default>(
        dense: &mut Dense<T>, atoms: &[(i64, f64)], width: usize, mut value: impl FnMut(i64, &mut dyn SolverWork) -> Outcome<T>,
        work: &mut dyn SolverWork,
    ) -> Outcome<()> {
        let offsets = if width == 0 { 0..=0 } else { 1..=width as i64 };
        let Some(high) = atoms.iter().map(|&(ahead, _)| ahead + offsets.end()).max() else { return Ok(()) };
        let high = usize::try_from(high).map_err(|_| "negative queue position").numerical()?;
        if dense.values.len() <= high {
            reserve_solver_items::<(T, bool)>(work, high + 1 - dense.values.len()).spent()?;
            dense.values.resize(high + 1, T::default());
            dense.read.resize(high + 1, false);
        }
        for &(ahead, _) in atoms {
            let first = usize::try_from(ahead + offsets.start()).map_err(|_| "negative queue position").numerical()?;
            let last = usize::try_from(ahead + offsets.end()).map_err(|_| "negative queue position").numerical()?;
            for x in first..=last {
                if !dense.read[x] {
                    dense.values[x] = value(x as i64, work)?;
                    dense.read[x] = true;
                }
            }
        }
        Ok(())
    }

    /// Σ_a w_a value(a + j) per j from a filled `dense` (`fill_dense`).
    fn read_dense<T: Copy, A: Default + Clone>(
        dense: &Dense<T>, atoms: &[(i64, f64)], width: usize, add: impl Fn(&mut A, T, f64),
    ) -> Vec<A> {
        let (first, count) = if width == 0 { (0, 1) } else { (1, width) };
        let mut out = vec![A::default(); count];
        for &(ahead, weight) in atoms {
            let base = (ahead + first) as usize;
            for (acc, &at) in out.iter_mut().zip(&dense.values[base..base + count]) {
                add(acc, at, weight);
            }
        }
        out
    }

    /// (K, K_C) of the lot at position x through `flight`: the probability
    /// that it fills before the command takes effect and E[price change to
    /// that fill; filled] in ticks, the share of commands the law never
    /// answers following the Keep policy (W, C). With `served` the lot was
    /// left at x − S by the live row's aggregate on that channel, the
    /// expectation over S < x with no change carried in (`flown_range`).
    fn flown_raw(
        &self, side: i8, flight: &kernel::InFlight, x: i64, served: Option<usize>, work: &mut dyn SolverWork,
    ) -> Outcome<[f64; 4]> {
        let table = &self.continuation.sides[usize::from(side > 0)];
        work.charge(flight.weights.len()).spent()?;
        let served = match served {
            Some(measure) => {
                let pmf = self.pmfs.get(measure).ok_or("queue service measure outside the market law").numerical()?;
                work.charge(kernel::QueueContinuation::work(pmf).saturating_mul(flight.weights.len())).spent()?;
                Some((measure, pmf, self.review.impact_pmf(measure).model()?))
            }
            None => None,
        };
        let lot = match served {
            Some((measure, ..)) => self.lot_at(side, Some(measure), x, work)?,
            None => table.lot(x).coverage()?,
        };
        // Past the held table the position has no value (its coverage); a
        // failure within it is a table without the row's service measure
        // (the model's).
        if !table.covers(x) {
            return Err(Unvalued::coverage("Unknown: queue position past the held queue continuation"));
        }
        // Summation by parts bounds a CDF perturbation by the sum of
        // adjacent payoff changes, including the final unanswered atom.
        let (mut fill, mut mark) = (flight.unanswered * lot.fill, flight.unanswered * lot.mark);
        let (mut previous_fill, mut previous_mark) = (0.0, 0.0);
        let (mut fill_variation, mut mark_variation) = (0.0, 0.0);
        for (node, &weight) in flight.weights.iter().enumerate().skip(1) {
            let (within, within_mark) = match served {
                Some((measure, pmf, impact)) => table.window_after(node, measure, pmf, impact, 0.0, x).model()?,
                None => table.window(node, x).coverage()?,
            };
            fill += weight * within;
            mark += weight * within_mark;
            fill_variation += (within - previous_fill).abs();
            mark_variation += (within_mark - previous_mark).abs();
            (previous_fill, previous_mark) = (within, within_mark);
        }
        Ok([fill, mark, fill_variation + (lot.fill - previous_fill).abs(), mark_variation + (lot.mark - previous_mark).abs()])
    }

    /// The continuation lot at x (`lots`), without a carried change.
    fn lot_at(&self, side: i8, served: Option<usize>, x: i64, work: &mut dyn SolverWork) -> Outcome<kernel::ContinuationLot> {
        Ok(self.lot_range(side, served, &[(x, 1.0)], 0, work)?[0])
    }

    /// Σ_a w_a lot(a + j) for j = 1..=`width` (`width` 0: the lot at each
    /// atom a), without a carried change (`lots`).
    fn lot_range(
        &self, side: i8, served: Option<usize>, atoms: &[(i64, f64)], width: usize, work: &mut dyn SolverWork,
    ) -> Outcome<Vec<kernel::ContinuationLot>> {
        let key = (side, served.unwrap_or(usize::MAX));
        let mut dense = self.lots.borrow_mut().remove(&key).unwrap_or_default();
        let table = &self.continuation.sides[usize::from(side > 0)];
        let filled = Self::fill_dense(&mut dense, atoms, width, |x, work| match served {
            Some(measure) => {
                let pmf = self.pmfs.get(measure).ok_or("queue service measure outside the market law").numerical()?;
                work.charge(kernel::QueueContinuation::work(pmf)).spent()?;
                if !table.covers(x) {
                    return Err(Unvalued::coverage("Unknown: queue position past the held queue continuation"));
                }
                table.lot_after(measure, pmf, self.review.impact_pmf(measure).model()?, 0.0, x).model()
            }
            None => table.lot(x).coverage(),
        }, work);
        let out = filled.map(|()| Self::read_dense(&dense, atoms, width, |acc: &mut kernel::ContinuationLot, at, weight| acc.add(&at, weight)));
        self.lots.borrow_mut().insert(key, dense);
        out
    }

    /// The queue law of `present` after live row `row` (#407 K6), lot by
    /// lot: what its queue value U(ℓ) needs beyond the inventory its later
    /// fills start from (`remainder_values`). With `served` = the row's
    /// channel, the row is the aggregate trade that reaches this order: the
    /// law is its own future after the row over every quantity S of the
    /// aggregate (the lots S fills now are valued by the row's branches),
    /// the lots S leaves at position ⌈a⌉ + j − S.
    ///
    /// The policy and its tables are `kernel::queue_continuation`'s:
    /// - Resting, own touch unchanged by the row (Keep): lot j fills with
    ///   W_j + R_j K_j at the conditional mean fill time t_j = t − τ_row −
    ///   F_j/W_j, its price change C_j + R_j K^C_j + C^R_j K_j, its margin over
    ///   D_j, and the policy's Cancel request is owed when lot j is the last
    ///   and neither the row nor the continuation fills it: 1 − N_j − W_j.
    ///   (W, C, F, D, R, C_R)_j the continuation at lot j's position, (K,
    ///   K^C)_j the Cancel flight at the front position j after a receding
    ///   end. V is read at t_j, its expectation over the fill time up to the
    ///   published time-curvature bound of V (`PointValueStrip::error`).
    /// - Resting, own touch changed by the row: the policy cancels now, one
    ///   request owed unless the row filled the lot (1 − N_j), and the order
    ///   stays exposed through the Cancel's flight where a same-price
    ///   aggregate still reaches it (in front of a receded touch at position
    ///   j, else at its own position).
    /// - A Cancel in flight, or the old generation of an Amend in flight:
    ///   the same exposure through the rest of its own command's flight from
    ///   the row's time, no request, its margin over the mean flight.
    /// The row's own price change is carried into every later fill.
    fn remainder_law(
        &self, row: &kernel::LivePointRow, present: &Present, served: Option<usize>, work: &mut dyn SolverWork,
    ) -> Outcome<Vec<RemainderLot>> {
        let width = usize::try_from(present.width).map_err(|_| "negative remainder quantity").numerical()?;
        work.charge(width.saturating_add(1)).spent()?;
        reserve_solver_items::<RemainderLot>(work, width).spent()?;
        let ScanOrder { side, price, age, .. } = present.order;
        let filled_now = match served {
            Some(measure) => Some(self.tails(measure, &present.order, row.elapsed_seconds, present.width, work)?),
            None => None,
        };
        // The queue ahead when the row's event arrives (thinned by the
        // removals until then, `queue_at`): every value below is its
        // expectation over these atoms, each table read at its own position.
        let queue = self.queue_at(&present.order, row.elapsed_seconds, work)?;
        let now = |j: usize| filled_now.as_ref().map_or(0.0, |tails| tails[j][0]);
        let atoms: Vec<(i64, f64)> = queue.atoms().collect();
        let (own_cut, own_after) = if side > 0 {
            (self.touch.bid_ticks, row.bid_after_ticks)
        } else {
            (self.touch.ask_ticks, row.ask_after_ticks)
        };
        let reachable = Self::at_or_inside(side, price, row.bid_after_ticks, row.ask_after_ticks);
        let resting = present.life.after() == Life::Resting;
        let keep = resting && reachable && own_after == own_cut;
        let receded = own_after != own_cut;
        let later = self.remaining - row.elapsed_seconds;
        let at_row = self.values.segment(later).coverage()?;
        let mut lots = Vec::with_capacity(width);
        if keep {
            let cancel = self.flight(Life::Cancelling, 0.0, work)?;
            // The lot over the atoms a of the queue, at x = a + j, with the
            // row's change carried into its marks (linear in the change).
            let change = if served.is_some() { row.carried_ticks } else { row.price_change_ticks };
            let over_queue = self.lot_range(side, served, &atoms, width, work)?;
            // The Cancel flight in front of the receded touch, from that
            // end's own time (no row change): its changes are in `recede_mark`.
            let in_front = self.flown_range(side, &cancel, None, &[(0, 1.0)], width, work)?;
            let moved = self.flight_cdf_error(&cancel, Life::Cancelling)?;
            for (j, (raw, &[flown, flown_mark, flown_range, mark_range])) in (1..=width).zip(over_queue.iter().zip(&in_front)) {
                let lot = kernel::ContinuationLot {
                    mark: raw.mark + raw.fill * change,
                    recede_mark: raw.recede_mark + raw.recede * change,
                    ..*raw
                };
                let fill = lot.fill + lot.recede * flown;
                // The conditional mean fill time lies within the tables'
                // longest; a lot whose mean fill time lies past the
                // operating end takes V at the operating end, the value
                // function's own terminal boundary.
                let mean = if lot.fill > 0.0 { lot.fill_seconds / lot.fill } else { 0.0 };
                let time = (later - mean).clamp((later - self.continuation.fill_seconds).max(0.0).min(later), later);
                lots.push(RemainderLot {
                    fill: fill.clamp(0.0, 1.0),
                    mark: lot.mark + lot.recede * flown_mark + lot.recede_mark * flown,
                    successor: time == later,
                    segment: if time == later { at_row } else { self.values.segment(time).coverage()? },
                    capital: lot.rest_seconds,
                    request: (1.0 - now(j) - lot.fill).max(0.0),
                    command: [
                        moved * lot.recede.abs() * flown_range,
                        moved * (lot.recede.abs() * mark_range + lot.recede_mark.abs() * flown_range),
                        0.0,
                    ],
                });
            }
        } else {
            // The policy's Cancel sent now, or the order's own command in
            // flight since its cut.
            let flight = if resting {
                self.flight(Life::Cancelling, 0.0, work)?
            } else {
                self.flight(present.life, age + row.elapsed_seconds, work)?
            };
            let moved = self.flight_cdf_error(&flight, if resting { Life::Cancelling } else { present.life })?;
            // The remaining flight of the answered share is within the
            // longest published window.
            let longest = self.continuation.windows.last().copied().unwrap_or(0.0);
            // In front of a receded touch the other orders of the level are
            // gone: lot j is at j. Otherwise at a + j. The row's change
            // moves every filled lot's mark by as much (linear).
            let reached = match (reachable, receded) {
                (false, _) => vec![[0.0; 4]; width],
                (true, true) => self.flown_range(side, &flight, None, &[(0, 1.0)], width, work)?,
                (true, false) => self.flown_range(side, &flight, served, &atoms, width, work)?,
            };
            let change = if served.is_some() && !receded { row.carried_ticks } else { row.price_change_ticks };
            for (j, &[flown, flown_mark, flown_range, mark_range]) in (1..=width).zip(&reached) {
                let flown_mark = flown_mark + flown * change;
                lots.push(RemainderLot {
                    fill: flown.clamp(0.0, 1.0), mark: flown_mark, successor: true, segment: at_row,
                    capital: flight.seconds * (1.0 - now(j)),
                    request: if resting { 1.0 - now(j) } else { 0.0 },
                    command: [
                        moved * flown_range, moved * (mark_range + flown_range * change.abs()),
                        moved * (2.0 * longest) * (1.0 - now(j)),
                    ],
                });
            }
        }
        if lots.iter().any(|lot| !(lot.fill.is_finite() && lot.mark.is_finite() && lot.capital.is_finite()
            && lot.command.iter().all(|error| error.is_finite())))
        {
            return Err(Unvalued::numerical("Unknown: remainder queue law is not finite"));
        }
        Ok(lots)
    }

    /// Queue values U(ℓ), ℓ = 0..=width, of an order after live row `index`,
    /// relative to the no-order value V, with `after` the inventory its
    /// later fills start from: one pass over the lots of its queue law,
    ///   U(ℓ) = Σ_{j≤ℓ} [fill_j (e + V(after + sj, t_j) − V(after + s(j−1), t_j))
    ///          + s u mark_j − ν_c Δc_j capital_j] − ν_r request_ℓ,
    /// e = s u (M̃ − p) − fee(p) the edge at the cut's prediction price and
    /// Δc_j lot j's margin. With each U(ℓ) comes the error bound of its
    /// reads: Σ_{j≤ℓ} fill_j D(lot j's pair), lot j reading one adjacent
    /// value difference with weight fill_j (#407 B), and the answer law's
    /// thinning behind the lot's flight windows (`RemainderLot::command`)
    /// times what the lot's fill, mark and margin time are worth.
    fn remainder_values(
        &self, law: &[RemainderLot], index: usize, present: &Present, after: i64, work: &mut dyn SolverWork,
    ) -> Outcome<Vec<[f64; 2]>> {
        let width = law.len();
        work.charge(width.saturating_add(1)).spent()?;
        reserve_solver_items::<[f64; 2]>(work, width.saturating_add(1)).spent()?;
        let ScanOrder { side, price, .. } = present.order;
        let s = i64::from(side);
        let u = self.money_per_lot_tick;
        let edge = self.edge(&present.order)?;
        let margin = self.capital_weight != 0.0;
        let mut previous_capital = if margin { self.capital_money(price, after.unsigned_abs())? } else { 0.0 };
        let mut values = Vec::with_capacity(width + 1);
        values.push([0.0; 2]);
        let (mut accumulated, mut error) = (0.0, 0.0);
        for (offset, lot) in law.iter().enumerate() {
            let j = offset as i64 + 1;
            if lot.fill > 0.0 || lot.command[0] > 0.0 {
                let (high, low) = (after + s * j, after + s * (j - 1));
                let step = if lot.successor {
                    self.row_value(index, high)? - self.row_value(index, low)?
                } else {
                    self.value_on(lot.segment, high)? - self.value_on(lot.segment, low)?
                };
                accumulated += lot.fill * (edge + step);
                error += lot.fill * self.pair_error(high.min(low))? + lot.command[0] * (edge + step).abs();
            }
            accumulated += s as f64 * u * lot.mark;
            error += u.abs() * lot.command[1];
            if margin {
                let capital = self.capital_money(price, after.unsigned_abs() + j as u64)?;
                accumulated -= self.capital_weight * (capital - previous_capital) * lot.capital;
                error += self.capital_weight.abs() * (capital - previous_capital).abs() * lot.command[2];
                previous_capital = capital;
            }
            values.push([accumulated - self.request_weight * lot.request, error]);
        }
        if values.iter().any(|value| !(value[0].is_finite() && value[1].is_finite())) {
            return Err(Unvalued::numerical("Unknown: remainder queue value is not finite"));
        }
        Ok(values)
    }

    /// The cache cell of `present` at live row `index`.
    fn remainder_cell(&self, index: usize, present: &Present, served: Option<usize>) -> Outcome<(usize, usize)> {
        let slot = usize::try_from(present.slot).map_err(|_| "generation slot overflow").numerical()?;
        Ok((slot, index * 2 + usize::from(served.is_some())))
    }

    /// The queue law of `present` after live row `index`, built once per
    /// (generation, row, served).
    fn remainder_law_at(
        &self, index: usize, row: &kernel::LivePointRow, present: &Present, served: Option<usize>, work: &mut dyn SolverWork,
    ) -> Outcome<std::rc::Rc<Vec<RemainderLot>>> {
        let (slot, cell) = self.remainder_cell(index, present, served)?;
        let cache = &self.remainders[usize::from(present.transient)];
        {
            let mut cache = cache.borrow_mut();
            if cache.entries.len() <= slot {
                cache.entries.resize_with(slot + 1, Vec::new);
            }
            let cells = &mut cache.entries[slot];
            if cells.len() <= cell {
                cells.resize_with(self.rows.len() * 2, RemainderEntry::default);
            }
            if let Some(law) = cells.get(cell).and_then(|entry| entry.law.clone()) {
                if law.len() as i64 >= present.lots {
                    return Ok(law);
                }
            }
        }
        let law = std::rc::Rc::new(self.remainder_law(row, present, served, work)?);
        let mut cache = cache.borrow_mut();
        let entry = &mut cache.entries[slot][cell];
        entry.law = Some(std::rc::Rc::clone(&law));
        entry.values.clear();
        Ok(law)
    }

    /// The queue values of `present` after live row `index` from inventory
    /// `after`: its queue law built once per (generation, row, served) and
    /// its values once per inventory.
    fn remainder(
        &self, index: usize, row: &kernel::LivePointRow, present: &Present, after: i64, served: Option<usize>,
        work: &mut dyn SolverWork,
    ) -> Outcome<std::rc::Rc<Vec<[f64; 2]>>> {
        let law = self.remainder_law_at(index, row, present, served, work)?;
        let (slot, cell) = self.remainder_cell(index, present, served)?;
        let offset = usize::try_from(after - self.value_base).map_err(|_| "Unknown: inventory outside the decision's value window").coverage()?;
        let cache = &self.remainders[usize::from(present.transient)];
        if let Some(Some(values)) = cache.borrow().entries[slot][cell].values.get(offset) {
            return Ok(std::rc::Rc::clone(values));
        }
        let values = std::rc::Rc::new(self.remainder_values(&law, index, present, after, work)?);
        if !(0..values.len() as i64).contains(&present.lots) {
            return Err(Unvalued::numerical("queue value cache does not cover its remainder"));
        }
        let mut cache = cache.borrow_mut();
        let entry = &mut cache.entries[slot][cell];
        if entry.values.len() <= offset {
            entry.values.resize(offset + 1, None);
        }
        entry.values[offset] = Some(std::rc::Rc::clone(&values));
        Ok(values)
    }

    /// X̃(n) of `fold` at a node of the value strip (`Fold::rows`).
    fn folded_node(&self, fold: &Fold, node: usize, left_limit: bool, lots: i64, work: &mut dyn SolverWork) -> Outcome<f64> {
        let offset = usize::try_from(lots - self.value_base).ok().filter(|&offset| offset <= self.steps.len())
            .ok_or("Unknown: inventory outside the decision's value window").coverage()?;
        let mut rows = fold.rows.borrow_mut();
        let row = rows.entry((node, left_limit)).or_default();
        if let Some(&value) = row.get(offset).filter(|value| !value.is_nan()) {
            return Ok(value);
        }
        work.charge(fold.masses.len()).spent()?;
        let value = fold.mix(lots, |lots| self.values.node_value(node, lots, left_limit).coverage())?;
        if row.len() <= offset {
            reserve_solver_items::<f64>(work, self.steps.len() + 1 - row.len()).spent()?;
            row.resize(self.steps.len() + 1, f64::NAN);
        }
        row[offset] = value;
        Ok(value)
    }

    /// Σ_k m_k V(lots + s k, t) on the segment (node, share) of t.
    fn folded_value(&self, fold: &Fold, (node, share): (usize, f64), lots: i64, work: &mut dyn SolverWork) -> Outcome<f64> {
        let left = self.folded_node(fold, node, false, lots, work)?;
        if share == 0.0 {
            return Ok(left);
        }
        Ok(left + share * (self.folded_node(fold, node + 1, true, lots, work)? - left))
    }

    /// D̃ of the pair (`low`, `low` + 1): Σ_k m_k D(low + s k).
    fn folded_error(&self, fold: &Fold, low: i64, work: &mut dyn SolverWork) -> Outcome<f64> {
        let offset = usize::try_from(low - self.value_base).ok().filter(|&offset| offset < self.steps.len())
            .ok_or("Unknown: inventory outside the decision's value window").coverage()?;
        let mut errors = fold.errors.borrow_mut();
        if let Some(&value) = errors.get(offset).filter(|value| !value.is_nan()) {
            return Ok(value);
        }
        work.charge(fold.masses.len()).spent()?;
        let value = fold.mix(low, |low| self.pair_error(low))?;
        if errors.len() <= offset {
            reserve_solver_items::<f64>(work, self.steps.len() - errors.len()).spent()?;
            errors.resize(self.steps.len(), f64::NAN);
        }
        errors[offset] = value;
        Ok(value)
    }

    /// Σ_k m_k |V(low + 1 + s k, t) − V(low + s k, t)| at most, on the
    /// segment of t: the interpolation of the two nodes' folded absolute
    /// differences bounds the absolute difference of the interpolation.
    fn folded_step(&self, fold: &Fold, (node, share): (usize, f64), low: i64, work: &mut dyn SolverWork) -> Outcome<f64> {
        let offset = usize::try_from(low - self.value_base).ok().filter(|&offset| offset < self.steps.len())
            .ok_or("Unknown: inventory outside the decision's value window").coverage()?;
        let mut at = |node: usize, left_limit: bool| -> Outcome<f64> {
            let mut rows = fold.steps.borrow_mut();
            let row = rows.entry((node, left_limit)).or_default();
            if let Some(&value) = row.get(offset).filter(|value| !value.is_nan()) {
                return Ok(value);
            }
            work.charge(2 * fold.masses.len()).spent()?;
            let value = fold.mix(low, |low| Ok(
                (self.values.node_value(node, low + 1, left_limit).coverage()? - self.values.node_value(node, low, left_limit).coverage()?).abs()
            ))?;
            if row.len() <= offset {
                reserve_solver_items::<f64>(work, self.steps.len() - row.len()).spent()?;
                row.resize(self.steps.len(), f64::NAN);
            }
            row[offset] = value;
            Ok(value)
        };
        let left = at(node, false)?;
        if share == 0.0 {
            return Ok(left);
        }
        Ok((1.0 - share) * left + share * at(node + 1, true)?)
    }

    /// Σ_k m_k margin(|q + s k| + j) of an order at `price`.
    fn folded_capital(&self, fold: &Fold, price: i64, j: u64, work: &mut dyn SolverWork) -> Outcome<f64> {
        let index = usize::try_from(price.max(self.mark_tick) - self.mark_tick).map_err(|_| "capital price overflow").numerical()?;
        let at = usize::try_from(j).map_err(|_| "capital quantity overflow").numerical()?;
        if let Some(&value) = fold.capital.borrow().get(&index).and_then(|row| row.get(at)) {
            return Ok(value);
        }
        let q = self.inventory.get();
        let mut known = fold.capital.borrow_mut().remove(&index).unwrap_or_default();
        work.charge((at + 1 - known.len()).saturating_mul(fold.masses.len())).spent()?;
        reserve_solver_items::<f64>(work, at + 1 - known.len()).spent()?;
        let filled = (|| {
            for next in known.len() as u64..=j {
                known.push(fold.mix(q, |after| self.capital_money(price, after.unsigned_abs() + next))?);
            }
            Ok(known[at])
        })();
        fold.capital.borrow_mut().insert(index, known);
        filled
    }

    /// Σ_k m_k U(ℓ; q + s k) for ℓ = `lowest`..=`highest` of `target`'s
    /// queue law `law` after a live row, added to `out` with the
    /// error bound of its reads in `errors`: `remainder_values` at every
    /// inventory the fold leaves, in one pass over the lots. Each term of
    /// U is linear in what it reads at the starting inventory (V at the
    /// lot's time, the margin of the gross position) or does not depend on
    /// it (the edge, the mark, the request), so the mixture reads the folds.
    fn folded_remainder(
        &self, fold: &Fold, law: &[RemainderLot], target: &Present, lowest: i64, out: &mut [f64], errors: &mut [f64],
        work: &mut dyn SolverWork,
    ) -> Outcome<()> {
        let highest = target.lots;
        if law.len() < highest as usize {
            return Err(Unvalued::numerical("queue law does not cover its remainder"));
        }
        work.charge((highest as usize).saturating_add(1)).spent()?;
        let q = self.inventory.get();
        let ScanOrder { side, price, .. } = target.order;
        let s = i64::from(side);
        let u = self.money_per_lot_tick;
        let edge = self.edge(&target.order)?;
        let margin = self.capital_weight != 0.0;
        let mut previous_capital = if margin { self.folded_capital(fold, price, 0, work)? } else { 0.0 };
        let (mut accumulated, mut error) = (0.0, 0.0);
        for j in 1..=highest {
            let lot = &law[j as usize - 1];
            let (high, low) = (q + s * j, q + s * (j - 1));
            if lot.fill > 0.0 {
                let step = self.folded_value(fold, lot.segment, high, work)? - self.folded_value(fold, lot.segment, low, work)?;
                accumulated += lot.fill * (fold.total * edge + step);
                error += lot.fill * self.folded_error(fold, high.min(low), work)?;
            }
            if lot.command[0] > 0.0 {
                // Σ_k m_k |e + step_k| ≤ Σ m |e| + Σ_k m_k |step_k|.
                error += lot.command[0] * (fold.total * edge.abs() + self.folded_step(fold, lot.segment, high.min(low), work)?);
            }
            accumulated += fold.total * s as f64 * u * lot.mark;
            error += fold.total * u.abs() * lot.command[1];
            if margin {
                // The margin grows with the gross position at every
                // inventory of the fold, so the folded step is the fold of
                // its absolute steps.
                let capital = self.folded_capital(fold, price, j as u64, work)?;
                accumulated -= self.capital_weight * (capital - previous_capital) * lot.capital;
                error += self.capital_weight.abs() * (capital - previous_capital).abs() * lot.command[2];
                previous_capital = capital;
            }
            if j >= lowest {
                let value = accumulated - fold.total * self.request_weight * lot.request;
                if !(value.is_finite() && error.is_finite()) {
                    return Err(Unvalued::numerical("Unknown: remainder queue value is not finite"));
                }
                out[(j - lowest) as usize] += value;
                errors[(j - lowest) as usize] += error;
            }
        }
        Ok(())
    }

    /// The two-sided terms of every target lot against the other order's
    /// later fills (#407 K3/K7 and C, final design §11), as the prefix
    /// table of the other order (`JointTable`), built once per row, target
    /// side, other law and inventory (`joints`) and read by every price row
    /// of the target side with its own law. Each order's queue value sums
    /// its own lots' V differences from the same inventory, so the lots
    /// that both sides fill after the row are owed
    ///   Σ_{i≤ℓ_t, j≤ℓ_o} P(K_t ≥ i, K_o ≥ j) κ(q + s_t i + s_o j),
    /// κ(n) = 2V(n) − V(n − 1) − V(n + 1) at the row's successor time.
    ///
    /// The joint tail (#407 C). The published continuation gives each
    /// side's later fills as its own marginal law per lot
    /// (`kernel::QueueContinuation`): both are functionals of one sequence
    /// of public events (a trade serves one side, a touch change ends
    /// either, the removals thin both queues) and of one time window while a
    /// command is in flight, and the publication holds no node Z given
    /// which the two sides' fills are independent, nor a joint recursion
    /// over both queues. So neither P(K_t ≥ i) P(K_o ≥ j) nor an integral
    /// E_Z[T_t(Z) T_o(Z)] is the joint tail under the published law: the
    /// terms take the feasible joint support of the two marginals, the
    /// Fréchet interval of every lot pair (`JointTable`).
    fn two_sided_row(
        &self, index: usize, target: &Present, other: Option<(&Present, &std::rc::Rc<Vec<RemainderLot>>)>,
        work: &mut dyn SolverWork,
    ) -> Outcome<Option<std::rc::Rc<JointTable>>> {
        let count = usize::try_from(target.lots).map_err(|_| "negative target quantity").numerical()?;
        let Some((order, law)) = other else { return Ok(None) };
        let q = self.inventory.get();
        let key = (index, target.order.side, std::rc::Rc::as_ptr(law) as usize, q, order.lots);
        let cache = &self.joints[usize::from(order.transient)];
        if let Some(table) = cache.borrow().get(&key).filter(|table| table.lots >= count) {
            return Ok(Some(std::rc::Rc::clone(table)));
        }
        let other_lots = usize::try_from(order.lots).map_err(|_| "negative other quantity").numerical()?;
        let (s_t, s_o) = (i64::from(target.order.side), i64::from(order.order.side));
        if s_o != -s_t {
            return Err(Unvalued::numerical("two-sided row of two orders on one side"));
        }
        // κ and its error by d = i − j, i ≤ count and j ≤ other_lots: the
        // inventory after target lot i and the other's lot j is q + s_t d.
        let span = count + other_lots;
        work.charge(span).spent()?;
        reserve_solver_items::<(f64, f64)>(work, span).spent()?;
        // A position outside the value window is Unknown only for a lot
        // pair that reads it (the other's lot fills later).
        let mut diagonal: Vec<Outcome<(f64, f64)>> = Vec::with_capacity(span.saturating_sub(1));
        for d in 1 - other_lots as i64..count as i64 {
            let after = q + s_t * d;
            diagonal.push(self.curvature(index, after)
                .and_then(|kappa| Ok((kappa, self.pair_error(after - 1)? + self.pair_error(after)?))));
        }
        let table = std::rc::Rc::new(JointTable::build(
            law, other_lots, count, |i, j| diagonal[i + other_lots - 1 - j].clone(), work,
        )?);
        cache.borrow_mut().insert(key, std::rc::Rc::clone(&table));
        Ok(Some(table))
    }

    /// Point value of the branches of live row `index` in which `target`
    /// is present with ℓ = `lowest`..=`target.lots` remaining lots, beside
    /// `other` on the opposite side, added to `out[ℓ − lowest]` (#407
    /// K3/K7), with the weight of its reads of V in adjacent value
    /// differences added to `reads[ℓ − lowest]` (`value_action`). The row's
    /// aggregate trade fills the order it reaches (at or inside the cut
    /// touch on side −aggressor, in the book at the row) by the same-price
    /// FIFO law, F = min(ℓ, K) with P(K ≥ k) = T_k; one aggregate has one
    /// aggressor and one price, so at most one order fills.
    ///
    /// The row reaches the target: with g(k) = V(q + sk, t − τ) + k e +
    /// U_other(q + sk) the value after k fills (the other order's queue
    /// value at the net inventory), E[g(F_ℓ)] = g(0) + Σ_{k≤ℓ} T_k (g(k) −
    /// g(k−1)), so lot ℓ adds
    ///   T_ℓ [e + V(q + sℓ) − V(q + s(ℓ−1)) + U_other(q + sℓ) − U_other(q + s(ℓ−1))]
    ///     + s u C_ℓ + U_target(ℓ) − U_target(ℓ − 1) + (two-sided row of ℓ)
    /// to the value at ℓ − 1: the exact marginal of final design §11, with
    /// e = s u (M̃ − p) − fee(p), C_ℓ = E[ΔM̃ · 1{K ≥ ℓ}] (`reached_change`)
    /// and U_target the target's own future after the row over every
    /// quantity of the aggregate. Every ℓ follows from one pass.
    ///
    /// The row reaches the other order: its fills k move the inventory the
    /// target's later fills start from, Σ_k P(K = k) U_target(ℓ; q + s'k).
    /// Otherwise both keep their queue through the row.
    ///
    /// The two-sided rows are known only within their range over the joint
    /// laws of the two later fills (`two_sided_row`): `out` takes the least
    /// value and `upper` the greatest.
    ///
    /// Errors (#407 B, `Search::errors`). Every read of V beyond the row's
    /// own V(q, t − τ), which every plan of the cut reads with weight one,
    /// is an adjacent value difference with a weight: `reads` takes
    /// Σ |weight| D(pair), each read at its own pair's D (`pair_error`):
    /// the immediate fills T_k of the reached order at lot k's pair, each
    /// remainder's later fills at its lots' pairs from the inventory they
    /// start from, and the two differences of every κ at the largest joint
    /// mass of its lot pair. `delta` takes the same for this branch less
    /// the branch of the other order alone in the same state (the plan
    /// without the target): the other order's reads from the same inventory
    /// with the same weight are common to both and cancel exactly, so what
    /// is left of them is the mass the target's immediate fills move,
    /// Σ_{k≥1} P(F = k) [e_o(q + sk) + e_o(q)], e_o(n) the error of the
    /// other's remainder from inventory n; where the row reaches the other
    /// order its own immediate fills and its served remainder cancel whole.
    #[allow(clippy::too_many_arguments)]
    fn branch(
        &self, index: usize, row: &kernel::LivePointRow, target: &Present, lowest: i64, other: Option<&Present>,
        out: &mut [f64], upper: &mut [f64], reads: &mut [f64], delta: &mut [f64], work: &mut dyn SolverWork,
    ) -> Outcome<()> {
        let q = self.inventory.get();
        let u = self.money_per_lot_tick;
        let highest = target.lots;
        if lowest < 1 || highest < lowest || out.len() as i64 != highest - lowest + 1 || reads.len() != out.len()
            || upper.len() != out.len() || delta.len() != out.len()
        {
            return Err(Unvalued::numerical("live branch has no quantity range"));
        }
        work.charge(out.len().saturating_mul(2).saturating_add(1)).spent()?;
        let other = other.filter(|order| order.lots > 0);
        let target_served = self.serves(row, target);
        let other_served = if target_served.is_some() { None } else { other.and_then(|order| self.serves(row, order)) };
        let other_law = match other {
            Some(order) => Some(self.remainder_law_at(index, row, order, other_served, work)?),
            None => None,
        };
        let own_law = self.remainder_law_at(index, row, target, target_served, work)?;
        let two_sided = self.two_sided_row(index, target, other.zip(other_law.as_ref()), work)?;
        let two_sided_lot = |k: i64| -> Outcome<[f64; 3]> {
            match &two_sided {
                Some(table) => table.bounds(k as usize, own_law[k as usize - 1].fill),
                None => Ok([0.0; 3]),
            }
        };
        // [U_other, its error] with the other's later fills from `after`.
        let other_at = |after: i64, work: &mut dyn SolverWork| -> Outcome<[f64; 2]> {
            match other {
                Some(order) => Ok(self.remainder(index, row, order, after, None, work)?[order.lots as usize]),
                None => Ok([0.0; 2]),
            }
        };
        let side = target.order.side;
        if let Some(measure) = target_served {
            let s = i64::from(side);
            let tails = self.tails(measure, &target.order, row.elapsed_seconds, highest, work)?;
            let own = self.remainder(index, row, target, q, Some(measure), work)?;
            let edge = self.edge(&target.order)?;
            let [other_value, other_error] = other_at(q, work)?;
            let mut level = self.row_value(index, q)? + other_value;
            let mut accumulated = level;
            // The other order's later reads from the inventories the
            // target's immediate fills leave (`Shifted`).
            let mut shifted = Shifted::new(other_error, tails[1][0]);
            let (mut immediate, mut joint) = (0.0, [0.0; 3]);
            for k in 1..=highest {
                let at = tails[k as usize];
                // T_k is nonincreasing: once zero, no later lot fills here.
                if at[0] > 0.0 {
                    let after = q + s * k;
                    let [other_value, other_error] = other_at(after, work)?;
                    let next = self.row_value(index, after)? + k as f64 * edge + other_value;
                    accumulated += at[0] * (next - level);
                    level = next;
                    immediate += at[0] * self.pair_error(after.min(after - s))?;
                    shifted.fill(at[0], other_error);
                }
                accumulated += s as f64 * u * Self::reached_change(row.carried_ticks, at);
                for (sum, term) in joint.iter_mut().zip(two_sided_lot(k)?) {
                    *sum += term;
                }
                if k >= lowest {
                    let offset = (k - lowest) as usize;
                    let [own_value, own_error] = own[k as usize];
                    out[offset] += accumulated + own_value + joint[0];
                    upper[offset] += accumulated + own_value + joint[1];
                    reads[offset] += immediate + own_error + shifted.reads() + joint[2];
                    delta[offset] += immediate + own_error + joint[2] + shifted.moved();
                }
            }
            return Ok(());
        }
        // The target's two-sided rows, by quantity.
        let mut joint = Vec::with_capacity(out.len());
        let mut joint_sum = [0.0; 3];
        for k in 1..=highest {
            for (sum, term) in joint_sum.iter_mut().zip(two_sided_lot(k)?) {
                *sum += term;
            }
            if k >= lowest {
                joint.push(joint_sum);
            }
        }
        if let (Some(order), Some(measure)) = (other, other_served) {
            let s = i64::from(order.order.side);
            let tails = self.tails(measure, &order.order, row.elapsed_seconds, order.lots, work)?;
            let edge = self.edge(&order.order)?;
            let [mut constant, mut common] = self.remainder(index, row, order, q, Some(measure), work)?[order.lots as usize];
            // The fold of this order's fills at the row, shared by every
            // price row of the target's side.
            let key = (index, order.slot, order.lots, q);
            let known = self.folds.borrow().get(&key).cloned();
            let fold = match known {
                Some(fold) => fold,
                None => {
                    let fold = std::rc::Rc::new(Fold::of(|k| tails[k][0], s, order.lots, work)?);
                    self.folds.borrow_mut().insert(key, std::rc::Rc::clone(&fold));
                    fold
                }
            };
            for k in 1..=order.lots {
                let at = tails[k as usize];
                constant += s as f64 * u * Self::reached_change(row.carried_ticks, at);
                if at[0] > 0.0 {
                    let after = q + s * k;
                    common += at[0] * self.pair_error(after.min(after - s))?;
                }
            }
            for &(shift, mass) in &fold.masses {
                constant += mass * (self.row_value(index, q + shift)? + (shift * s) as f64 * edge);
            }
            let mut own = vec![0.0; out.len()];
            let mut own_error = vec![0.0; out.len()];
            self.folded_remainder(&fold, &own_law, target, lowest, &mut own, &mut own_error, work)?;
            for (offset, [low, high, joint_error]) in joint.into_iter().enumerate() {
                out[offset] += constant + own[offset] + low;
                upper[offset] += constant + own[offset] + high;
                reads[offset] += common + own_error[offset] + joint_error;
                delta[offset] += own_error[offset] + joint_error;
            }
            return Ok(());
        }
        let [other_value, other_error] = other_at(q, work)?;
        let base = self.row_value(index, q)? + other_value;
        let own = self.remainder(index, row, target, q, None, work)?;
        for (offset, ([low, high, joint_error], lots)) in joint.into_iter().zip(lowest..=highest).enumerate() {
            let [own_value, own_error] = own[lots as usize];
            out[offset] += base + own_value + low;
            upper[offset] += base + own_value + high;
            reads[offset] += own_error + other_error + joint_error;
            delta[offset] += own_error + joint_error;
        }
        Ok(())
    }

    fn present(generation: &Generation, lots: i64, in_row: bool, transient: bool) -> Present {
        Present {
            slot: generation.slot, transient, order: generation.order, lots, width: lots,
            life: generation.life.after(), in_row,
        }
    }

    /// Q(a, L) for every target quantity L in the action's range, with the
    /// first prediction of each (#407 K3/K7/K8):
    ///   Q(a, L) = Σ_r π_r Σ_{i,j} J_r(i, j) B_r(target state i at L, other state j)
    ///     + Σ_r π_r [u q ΔM_r − μ u² q² Var_r] − ν_c c(L) E[τ] − ν_r·requests,
    /// J_r the joint mass of the two sides' command states at the row (their
    /// nodes over the row's own time law, `kernel::CommandNodes`), B the
    /// branch value (`branch`) and c(L) the margin of the gross exposure.
    /// Every candidate is the same finite-horizon total against the same V;
    /// nothing is divided by a candidate's duration.
    ///
    /// Joint command states (final design §6: command outcomes share one
    /// conditional node; their marginals are never multiplied as if
    /// independent). When one side's state is determined at the row the
    /// joint mass is exactly the other side's marginal. When both are
    /// uncertain no published law gives their joint mass, so the value is
    /// the range of Σ J B over every coupling J of the two marginals (a
    /// linear function over the transportation polytope: its extremes are
    /// at the polytope's vertices, `couplings`), and over the ends of an
    /// undetermined marginal (`side_states`). The row's extremes are taken
    /// row by row: a relaxation, so the range encloses the value of every
    /// joint law with those marginals. `Valued` carries both ends.
    ///
    /// Errors (#407 B): with each value comes the error bound of its reads
    /// of V, each adjacent difference at its own pair's D (the largest over
    /// the couplings, `branch`) and, when a command law is read, Σ_r π_r
    /// times the spread of the row's branch values: a command share read
    /// within the answer laws' discretization d moves the value by at most
    /// 2d times that spread. An embedded action (`ScanAction::embedded`)
    /// also carries its difference from the plan without the target under
    /// the same joint law, with the error of that difference (`Gain`).
    ///
    /// The fill moments of the target side accumulate from the same tails
    /// in the same pass, so the winner keeps the prediction that valued it.
    fn value_action(&self, action: &ScanAction, ends: &[[usize; 2]], work: &mut dyn SolverWork) -> Outcome<Vec<Valued>> {
        let variable = action.target.variable();
        let (lowest, highest) = (*action.lots.start(), *action.lots.end());
        let count = match variable {
            Some(_) if lowest >= 1 && highest >= lowest => usize::try_from(highest - lowest + 1).map_err(|_| "live quantity range overflow").numerical()?,
            Some(_) => return Err(Unvalued::numerical("live action has no target quantity")),
            None => 1,
        };
        if ends.is_empty() {
            return Err(Unvalued::numerical("live action valued at no end"));
        }
        work.charge(count.saturating_mul(self.rows.len().saturating_add(1)).saturating_mul(ends.len())).spent()?;
        reserve_solver_items::<f64>(work, count.saturating_mul(24 + 6 * ends.len())).spent()?;
        let price = action.target.generations().chain(action.other.generations())
            .map(|generation| generation.order.price).fold(self.touch.mark_floor_ticks, i64::max);
        let fixed = self.inventory.get().unsigned_abs()
            + action.other.generations().map(|generation| generation.lots.unsigned_abs()).max().unwrap_or(0);
        let old = match action.target {
            SideLaw::Amend { old, .. } => old.lots.unsigned_abs(),
            _ => 0,
        };
        let commanded = action.target.commanded() || action.other.commanded();
        let holding = self.holding();
        // A new Post refused without a receipt by the review's end keeps its
        // margin reserved until the receipt (#659 106ce6d1): its capital at
        // the bound on that expected time, priced like the old scan's
        // `refusal_reserve`.
        let new_post = matches!(action.target, SideLaw::One(generation) if generation.life == Life::Posted && generation.order.age == 0.0)
            || matches!(action.target, SideLaw::Following(_));
        let refusal_seconds = if new_post && self.capital_weight != 0.0 {
            self.statistical.set(self.statistical.get().max(self.clock.resolution().model()?[0]));
            // The structural tail already prices the outstanding rejection
            // mass after the last published receipt. Up to that receipt,
            // allow for the CDF's thinning across the integrated interval.
            *self.refusal_tail.get_or_init(|| {
                let bound = kernel::InventoryReview::post_refusal_tail_seconds(&self.clock, &self.rows, work).lawful()?;
                let last = self.clock.closed_post_refusals().model()?.last().map_or(0.0, |point| point.seconds);
                Ok(bound + self.clock.thinning().model()?[0] * last)
            }).as_ref().map_err(Clone::clone)?
        } else {
            0.0
        };
        let resting = self.inventory.get().unsigned_abs();
        let concurrent = action.other.generations().map(|generation| generation.lots.unsigned_abs()).max().unwrap_or(0);
        let mut base = Vec::with_capacity(count);
        for offset in 0..count {
            let lots = if variable.is_some() { (lowest + offset as i64).unsigned_abs() } else { 0 };
            let mut value = holding - self.request_weight * action.requests;
            if self.capital_weight != 0.0 {
                value -= self.capital_weight * self.capital_money(price, fixed + old.max(lots))? * self.expected_seconds;
            }
            if refusal_seconds != 0.0 {
                let mut margin = self.capital_money(price, resting + concurrent + lots)?;
                if concurrent == 0 {
                    margin = (margin - self.capital_money(price, resting)?).next_up();
                }
                let cost = ((margin.max(0.0) * refusal_seconds).next_up() * self.capital_weight).next_up();
                if !cost.is_finite() {
                    return Err(Unvalued::numerical("Unknown: Post rejection reservation cost is not finite"));
                }
                value -= cost;
            }
            base.push(value);
        }
        // The same terms of the plan without the target (`ScanAction::
        // embedded`): the other side alone, one request less, no refusal
        // reservation of the target's.
        let base_without = if action.embedded {
            let price = action.other.generations().map(|generation| generation.order.price).fold(self.touch.mark_floor_ticks, i64::max);
            let mut value = holding - self.request_weight * (action.requests - 1.0);
            if self.capital_weight != 0.0 {
                value -= self.capital_weight * self.capital_money(price, fixed)? * self.expected_seconds;
            }
            value
        } else {
            0.0
        };
        // One accumulator per end of the outcome support: the masses differ
        // by end, the branch values do not (no branch reads an outcome
        // share: remainders read only whether a command was answered).
        let post_forecast = matches!(action.target, SideLaw::One(generation) | SideLaw::Following(generation)
            if generation.life == Life::Posted);
        let mut valued: Vec<Valued> = ends.iter().map(|_| Valued {
            values: base.clone(), upper: base.clone(), reads: vec![0.0; count], spread: vec![0.0; count],
            gain: action.embedded.then(|| Gain {
                low: base.iter().map(|value| value - base_without).collect(),
                high: base.iter().map(|value| value - base_without).collect(),
                error: vec![0.0; count], spread: vec![0.0; count],
            }),
            forecast: RowForecast {
                fill: 0.0, fixed: [0.0; 2], lots: vec![0.0; count], squared: vec![0.0; count],
                upper_only: post_forecast,
            },
        }).collect();
        // The branch value (least and greatest over the joint laws of the
        // two sides' later fills, `branch`) and reads of each (target state,
        // other state) of a row, per quantity.
        let mut branches: Vec<Vec<f64>> = (0..9).map(|_| vec![0.0; count]).collect();
        let mut branch_upper: Vec<Vec<f64>> = (0..9).map(|_| vec![0.0; count]).collect();
        let mut branch_reads: Vec<Vec<f64>> = (0..9).map(|_| vec![0.0; count]).collect();
        // Each branch's error against the branch without the target
        // (`branch`), and that branch's value by the other side's state.
        let mut branch_delta: Vec<Vec<f64>> = (0..9).map(|_| vec![0.0; count]).collect();
        let (mut alone, mut alone_reads) = ([0.0_f64; 3], [0.0_f64; 3]);
        // [least, greatest, error] of a row by quantity.
        let mut row_extremes: [Vec<f64>; 3] = std::array::from_fn(|_| vec![0.0_f64; count]);
        let mut states: Vec<(Marginals, Marginals)> = Vec::with_capacity(ends.len());
        let mut vertices: Vec<[f64; 9]> = Vec::new();
        // The other side's one state with mass one (`side_states`): an
        // empty side holds it at index 0 with no generation, as a resting
        // order holds it at index 0 live.
        let fixed_other_state = match action.other {
            SideLaw::Empty => Some(0),
            SideLaw::One(generation) if generation.life == Life::Resting => Some(0),
            _ => None,
        };
        let mut single_post = if matches!(action.target, SideLaw::One(generation)
            if generation.life == Life::Posted && generation.order.age == 0.0)
            && fixed_other_state.is_some()
        {
            let rows = self.rows.len();
            let search = if matches!(self.rejection_ends, [0.0, 0.0] | [0.0, 1.0] | [1.0, 1.0]) {
                0
            } else {
                (usize::BITS - rows.leading_zeros()) as usize
            };
            work.charge(count.saturating_mul(rows).saturating_mul(2 * search + 1)).spent()?;
            reserve_solver_items::<(f64, f64, f64)>(work, count.saturating_mul(rows)).spent()?;
            Some((0..count).map(|_| Vec::with_capacity(rows)).collect::<Vec<_>>())
        } else {
            None
        };
        let mut rejected_value = 0.0;
        for (index, row) in self.rows.iter().enumerate() {
            states.clear();
            let target = self.side_states(&action.target, index)?;
            let other = self.side_states(&action.other, index)?;
            states.resize(ends.len(), (target, other));
            // The mass allocator measures both accepted states against the
            // value of rejection, even when the rejection share is zero.
            let mut target_present = [false, false, single_post.is_some()];
            let mut other_present = [false; 3];
            let mut other_state: [Option<(Generation, bool)>; 3] = [None; 3];
            for (targets, others) in &states {
                for target in targets.as_slice() {
                    for i in 0..3 {
                        target_present[i] |= target[i].0 > 0.0;
                    }
                }
                for other in others.as_slice() {
                    for j in 0..3 {
                        if other[j].0 > 0.0 {
                            other_present[j] = true;
                            other_state[j] = other_state[j].or(other[j].1);
                        }
                    }
                }
            }
            // The target's state at index i is the same generation at every
            // end; only its mass differs.
            let target_state: [Option<(Generation, bool)>; 3] = [0, 1, 2].map(|i| states.iter()
                .flat_map(|(targets, _)| targets.as_slice())
                .find(|target| target[i].0 > 0.0).and_then(|target| target[i].1));
            for (end, (targets, _)) in states.iter().enumerate() {
                let forecast = &mut valued[end].forecast;
                let forecast_states = if post_forecast {
                    // An accepted Post can still be pending throughout the
                    // first step. Its live mass bounds each nonnegative fill moment.
                    let live = targets.as_slice().iter().map(|states| states[0])
                        .max_by(|left, right| left.0.total_cmp(&right.0))
                        .unwrap_or((0.0, None));
                    [live, (0.0, None), (0.0, None)]
                } else {
                    targets.states[0]
                };
                for (target_mass, target) in forecast_states {
                    if target_mass <= 0.0 { continue; }
                    let scanned = target.filter(|(generation, _)| variable.is_some_and(|variable| variable.slot == generation.slot));
                    let Some((generation, in_row)) = target else { continue };
                    let lots = if scanned.is_some() { highest } else { generation.lots };
                    let present = Self::present(&generation, lots, in_row, false);
                    let Some(measure) = self.serves(row, &present) else { continue };
                    let tails = self.tails(measure, &generation.order, row.elapsed_seconds, lots, work)?;
                    let weight = row.probability * target_mass;
                    forecast.fill += weight * tails[1][0];
                    let (mut expected, mut squared) = (0.0, 0.0);
                    for k in 1..=lots as usize {
                        expected += tails[k][0];
                        squared += (2 * k - 1) as f64 * tails[k][0];
                        if scanned.is_some() && k as i64 >= lowest {
                            let offset = k - lowest as usize;
                            forecast.lots[offset] += weight * expected;
                            forecast.squared[offset] += weight * squared;
                        }
                    }
                    if scanned.is_none() {
                        forecast.fixed[0] += weight * expected;
                        forecast.fixed[1] += weight * squared;
                    }
                }
            }
            // The branch of the other side alone in each of its states: the
            // plan without the target there. One order has no two-sided row,
            // so it is a point.
            for j in (0..3).filter(|&j| other_present[j]) {
                alone[j] = match other_state[j] {
                    Some((generation, in_row)) => {
                        let order = Self::present(&generation, generation.lots, in_row, false);
                        let (mut value, mut high, mut read, mut delta) = ([0.0], [0.0], [0.0], [0.0]);
                        self.branch(index, row, &order, order.lots, None, &mut value, &mut high, &mut read, &mut delta, work)?;
                        if high[0] != value[0] {
                            return Err(Unvalued::numerical("a single order's branch has a two-sided range"));
                        }
                        alone_reads[j] = read[0];
                        value[0]
                    }
                    None => {
                        alone_reads[j] = 0.0;
                        self.row_value(index, self.inventory.get())?
                    }
                };
            }
            for i in (0..3).filter(|&i| target_present[i]) {
                let target = target_state[i];
                let scanned = target.filter(|(generation, _)| variable.is_some_and(|variable| variable.slot == generation.slot));
                for j in (0..3).filter(|&j| other_present[j]) {
                    let other = other_state[j].map(|(generation, in_row)| Self::present(&generation, generation.lots, in_row, false));
                    let cell = 3 * i + j;
                    let (out, upper, reads, delta) =
                        (&mut branches[cell], &mut branch_upper[cell], &mut branch_reads[cell], &mut branch_delta[cell]);
                    out.fill(0.0);
                    upper.fill(0.0);
                    reads.fill(0.0);
                    delta.fill(0.0);
                    match (scanned, target) {
                        (Some((generation, in_row)), _) => {
                            let present = Self::present(&generation, highest, in_row, action.transient);
                            self.branch(index, row, &present, lowest, other.as_ref(), out, upper, reads, delta, work)?;
                        }
                        (None, Some((generation, in_row))) => {
                            let present = Self::present(&generation, generation.lots, in_row, false);
                            let (mut value, mut high, mut read, mut change) = ([0.0], [0.0], [0.0], [0.0]);
                            self.branch(
                                index, row, &present, generation.lots, other.as_ref(), &mut value, &mut high, &mut read,
                                &mut change, work,
                            )?;
                            out.fill(value[0]);
                            upper.fill(high[0]);
                            reads.fill(read[0]);
                            delta.fill(change[0]);
                        }
                        // No target: the other side alone, no difference from it.
                        (None, None) => {
                            out.fill(alone[j]);
                            upper.fill(alone[j]);
                            reads.fill(alone_reads[j]);
                        }
                    }
                }
            }
            if let (Some(increments), Some(other)) = (&mut single_post, fixed_other_state) {
                // The rejected Post leaves no target: its branch holds no
                // two-sided row and has one value.
                let rejected = branches[6 + other][0];
                if branch_upper[6 + other][0] != rejected {
                    return Err(Unvalued::numerical("rejected Post branch has a two-sided range"));
                }
                rejected_value += row.probability * rejected;
                for (offset, increments) in increments.iter_mut().enumerate() {
                    let accepted_low = branches[other][offset].min(branches[3 + other][offset]);
                    let accepted_high = branch_upper[other][offset].max(branch_upper[3 + other][offset]);
                    increments.push((accepted_low - rejected, accepted_high - rejected, row.probability));
                    let reads = (0..3).filter(|&state| target_present[state])
                        .map(|state| branch_reads[3 * state + other][offset]).fold(0.0_f64, f64::max);
                    let spread = if self.rejection_ends[0] == 1.0 {
                        0.0
                    } else if self.rejection_ends[1] == 0.0 {
                        accepted_high - accepted_low
                    } else {
                        accepted_high.max(rejected) - accepted_low.min(rejected)
                    };
                    // Against the rejected branch (the plan without the
                    // Post) only the accepted states differ.
                    let change = [0, 1].into_iter().filter(|&state| target_present[state])
                        .map(|state| branch_delta[3 * state + other][offset]).fold(0.0_f64, f64::max);
                    for value in &mut valued {
                        value.reads[offset] += row.probability * reads;
                        value.spread[offset] += row.probability * spread;
                        if let Some(gain) = &mut value.gain {
                            gain.error[offset] += row.probability * change;
                            gain.spread[offset] += row.probability * spread;
                        }
                    }
                }
                continue;
            }
            // The range of Σ J B over the joint masses of this row, per end,
            // with the largest error; and the spread of the present branches.
            // Then, for an embedded action, the same over the cells'
            // differences from the plan without the target, B(i, j) −
            // B_without(j): one joint law J for both plans (#407 C, the same
            // θ), whose other side's marginal is the compared plan's own, so
            // Σ_ij J_ij [B(i, j) − B_without(j)] is the action's difference
            // from it under that law, and a cell without the target is zero.
            for relative in [false, true] {
                if relative {
                    if !action.embedded { break; }
                    relative_cells(
                        [&mut branches, &mut branch_upper, &mut branch_delta], alone, [0, 1, 2].map(|i| target_state[i].is_some()),
                    );
                }
                let errors = if relative { &branch_delta } else { &branch_reads };
                for (end, (target_alternatives, other_alternatives)) in states.iter().enumerate() {
                    row_ranges(
                        [&branches, &branch_upper, errors], count, target_present, other_present, target_alternatives,
                        other_alternatives, &mut vertices, &mut row_extremes, work,
                    ).spent()?;
                    let valued = &mut valued[end];
                    let (low, high, error, spread) = match (relative, &mut valued.gain) {
                        (true, Some(gain)) => (&mut gain.low, &mut gain.high, &mut gain.error, &mut gain.spread),
                        _ => (&mut valued.values, &mut valued.upper, &mut valued.reads, &mut valued.spread),
                    };
                    // The cells a command share can move mass between.
                    let reachable: [bool; 3] = [0, 1, 2].map(|i| target_alternatives.as_slice().iter().any(|states| states[i].0 > 0.0));
                    for offset in 0..count {
                        low[offset] += row.probability * row_extremes[0][offset];
                        high[offset] += row.probability * row_extremes[1][offset];
                        error[offset] += row.probability * row_extremes[2][offset];
                        if commanded {
                            let (mut least, mut greatest) = (f64::INFINITY, f64::NEG_INFINITY);
                            for i in (0..3).filter(|&i| reachable[i]) {
                                for j in (0..3).filter(|&j| other_present[j]) {
                                    least = least.min(branches[3 * i + j][offset]);
                                    greatest = greatest.max(branch_upper[3 * i + j][offset]);
                                }
                            }
                            if greatest > least {
                                spread[offset] += row.probability * (greatest - least);
                            }
                        }
                    }
                }
            }
        }
        if let Some(increments) = &mut single_post {
            let acceptance = [1.0 - self.rejection_ends[1], 1.0 - self.rejection_ends[0]];
            for (offset, increments) in increments.iter_mut().enumerate() {
                let low = allocate_acceptance(increments, acceptance, false);
                let high = allocate_acceptance(increments, acceptance, true);
                for value in &mut valued {
                    value.values[offset] = base[offset] + rejected_value + low;
                    value.upper[offset] = base[offset] + rejected_value + high;
                    // The rejected branch is the plan without the Post.
                    if let Some(gain) = &mut value.gain {
                        gain.low[offset] = base[offset] - base_without + low;
                        gain.high[offset] = base[offset] - base_without + high;
                    }
                }
            }
        }
        if valued.iter().any(|valued| valued.values.iter().chain(&valued.upper).chain(&valued.reads).chain(&valued.spread)
            .chain(valued.gain.iter().flat_map(|gain| gain.low.iter().chain(&gain.high).chain(&gain.error).chain(&gain.spread)))
            .any(|value| !value.is_finite()))
        {
            return Err(Unvalued::numerical("Unknown: live action value is not finite"));
        }
        Ok(valued)
    }

    /// Evaluate the complete command support for each possible starting inventory.
    fn value_inventories(&self, action: &ScanAction, inventories: &[i64], work: &mut dyn SolverWork) -> Outcome<Vec<Valued>> {
        let mut valued = Vec::with_capacity(inventories.len());
        let booked = self.inventory.get();
        for &inventory in inventories {
            self.inventory.set(inventory);
            let result = self.value_action(action, &[[0, 0]], work);
            self.inventory.set(booked);
            valued.extend(result?);
        }
        Ok(valued)
    }

    /// Σ_r π_r [u q ΔM_r − μ u² q² Var_r]: the holding reward of the
    /// inventory under valuation through the step, the same for every action.
    fn holding(&self) -> f64 {
        let (u, q) = (self.money_per_lot_tick, self.inventory.get() as f64);
        self.rows.iter().map(|row| row.probability
            * (u * q * row.price_change_ticks - self.risk_weight * u * u * q * q * row.mark_variance_ticks)).sum()
    }

    /// The price row's scan is over: drop the laws of its variable generation.
    fn end_price_row(&self) {
        self.remainders[1].borrow_mut().entries.clear();
        self.joints[1].borrow_mut().clear();
    }
}

/// Turn the cells [least B, greatest B, error against the plan without the
/// target] of a live row into their differences from that plan, B(i, j) −
/// B_without(j), `alone`[j] the other side alone in its state j: a cell
/// whose state i holds no target is that plan itself, zero with no error.
fn relative_cells(cells: [&mut [Vec<f64>]; 3], alone: [f64; 3], target: [bool; 3]) {
    let [low, high, change] = cells;
    for cell in 0..9 {
        if target[cell / 3] {
            let without = alone[cell % 3];
            for (low, high) in low[cell].iter_mut().zip(high[cell].iter_mut()) {
                *low -= without;
                *high -= without;
            }
        } else {
            low[cell].fill(0.0);
            high[cell].fill(0.0);
            change[cell].fill(0.0);
        }
    }
}

/// [least, greatest, error] by quantity, into `extremes`, of Σ_ij J_ij C_ij
/// over the joint masses J of one live row, for the cells C given as
/// [least C, greatest C, error] by cell 3i + j and quantity: the values of
/// an action, or their differences from the plan without its target
/// (`LiveScan::value_action`). When one side's state is determined, or each
/// side has one marginal, the range is over the vertices of the
/// transportation polytope of each pair of alternatives (`couplings`); when
/// both sides are uncertain and a marginal has a support, it is the bound
/// linear in each marginal (`relaxed_row_bounds`).
#[allow(clippy::too_many_arguments)]
fn row_ranges(
    cells: [&[Vec<f64>]; 3], count: usize, target_present: [bool; 3], other_present: [bool; 3],
    target: &Marginals, other: &Marginals, vertices: &mut Vec<[f64; 9]>, extremes: &mut [Vec<f64>; 3],
    work: &mut dyn SolverWork,
) -> Result<()> {
    let target_count = target_present.iter().filter(|&&present| present).count();
    let other_count = other_present.iter().filter(|&&present| present).count();
    if target_count > 1 && other_count > 1 && (target.count > 1 || other.count > 1) {
        return relaxed_row_bounds(cells, count, target_present, other_present, target, other, extremes, work);
    }
    let [low, high, error] = cells;
    extremes[0][..count].fill(f64::INFINITY);
    extremes[1][..count].fill(f64::NEG_INFINITY);
    extremes[2][..count].fill(0.0);
    for target_states in target.as_slice() {
        let p: [f64; 3] = [0, 1, 2].map(|i| target_states[i].0.max(0.0));
        for other_states in other.as_slice() {
            let q: [f64; 3] = [0, 1, 2].map(|j| other_states[j].0.max(0.0));
            couplings(p, q, vertices, work)?;
            for coupling in vertices.iter() {
                for offset in 0..count {
                    let (mut least, mut greatest, mut read) = (0.0, 0.0, 0.0);
                    for (cell, &mass) in coupling.iter().enumerate() {
                        if mass > 0.0 {
                            least += mass * low[cell][offset];
                            greatest += mass * high[cell][offset];
                            read += mass * error[cell][offset];
                        }
                    }
                    extremes[0][offset] = extremes[0][offset].min(least);
                    extremes[1][offset] = extremes[1][offset].max(greatest);
                    extremes[2][offset] = extremes[2][offset].max(read);
                }
            }
        }
    }
    Ok(())
}

/// The range of Σ_ij J_ij B_ij over every coupling J of every pair of
/// marginals p ∈ `target`, q ∈ `other` (each the convex hull of its
/// alternatives), with the largest error, by quantity into `extremes`:
/// [lower, upper, error] (#407 K7). `cells` are [least B, greatest B,
/// error] by cell 3i + j and quantity. Each side is bounded with the
/// opposite marginal relaxed, Σ_ij J_ij B_ij ≥ Σ_i p_i min_j B_ij, and the
/// two bounds are intersected. Each bound is linear in its own marginal, so
/// its extremum over the hull is at an alternative, and it holds at every
/// marginal inside the hull, not only at the alternatives: the exact
/// minimum over the couplings is convex in the marginals and can lie inside
/// (final design §17, "冷启动拒单与相关性"), and it is never below this bound.
/// Every step runs over the quantities of one cell or state at a time.
fn relaxed_row_bounds(
    cells: [&[Vec<f64>]; 3], count: usize, target_present: [bool; 3], other_present: [bool; 3],
    target: &Marginals, other: &Marginals, extremes: &mut [Vec<f64>; 3], work: &mut dyn SolverWork,
) -> Result<()> {
    let [low, high, error] = cells;
    reserve_solver_items::<f64>(work, 12 * count)?;
    // Per own state: min_j least, max_j greatest, max_j error; then the
    // side's bounds over its alternatives.
    let mut by_state: [[Vec<f64>; 3]; 3] = std::array::from_fn(|_| std::array::from_fn(|_| vec![0.0; count]));
    let mut side: [Vec<f64>; 3] = std::array::from_fn(|_| vec![0.0; count]);
    for (transpose, marginals) in [(false, target), (true, other)] {
        let (own, opposite) = if transpose { (other_present, target_present) } else { (target_present, other_present) };
        for (i, [lower, upper, reads]) in by_state.iter_mut().enumerate() {
            if !own[i] {
                lower.fill(0.0);
                upper.fill(0.0);
                reads.fill(0.0);
                continue;
            }
            lower.fill(f64::INFINITY);
            upper.fill(f64::NEG_INFINITY);
            reads.fill(0.0);
            for j in (0..3).filter(|&j| opposite[j]) {
                let cell = if transpose { 3 * j + i } else { 3 * i + j };
                for offset in 0..count {
                    lower[offset] = lower[offset].min(low[cell][offset]);
                    upper[offset] = upper[offset].max(high[cell][offset]);
                    reads[offset] = reads[offset].max(error[cell][offset]);
                }
            }
        }
        side[0].fill(f64::INFINITY);
        side[1].fill(f64::NEG_INFINITY);
        side[2].fill(0.0);
        for states in marginals.as_slice() {
            let mass = [states[0].0, states[1].0, states[2].0];
            for (kind, bound) in side.iter_mut().enumerate() {
                let [first, second, third] = [&by_state[0][kind], &by_state[1][kind], &by_state[2][kind]];
                for offset in 0..count {
                    let weighted = mass[0] * first[offset] + mass[1] * second[offset] + mass[2] * third[offset];
                    bound[offset] = if kind == 0 { bound[offset].min(weighted) } else { bound[offset].max(weighted) };
                }
            }
        }
        for offset in 0..count {
            if transpose {
                extremes[0][offset] = extremes[0][offset].max(side[0][offset]);
                extremes[1][offset] = extremes[1][offset].min(side[1][offset]);
                extremes[2][offset] = extremes[2][offset].min(side[2][offset]);
            } else {
                extremes[0][offset] = side[0][offset];
                extremes[1][offset] = side[1][offset];
                extremes[2][offset] = side[2][offset];
            }
        }
    }
    Ok(())
}

/// Optimize a linear objective over per-row mass capacities and one common
/// interval on their sum. Negative costs are taken up to the upper total;
/// nonnegative costs are taken only to satisfy the lower total.
fn allocate_acceptance(rows: &mut [(f64, f64, f64)], acceptance: [f64; 2], maximize: bool) -> f64 {
    let cost = |row: &(f64, f64, f64)| if maximize { -row.1 } else { row.0 };
    let direction = if maximize { -1.0 } else { 1.0 };
    match acceptance {
        [0.0, 0.0] => return 0.0,
        [1.0, 1.0] => return direction * rows.iter().map(|row| row.2 * cost(row)).sum::<f64>(),
        [0.0, 1.0] => return direction * rows.iter().map(|row| row.2 * cost(row).min(0.0)).sum::<f64>(),
        _ => {}
    }
    rows.sort_unstable_by(|left, right| cost(left).total_cmp(&cost(right)));
    let mut used = 0.0;
    let mut total = 0.0;
    for row in rows {
        let increment = cost(row);
        let limit = if increment < 0.0 { acceptance[1] } else { acceptance[0] };
        let mass = row.2.min((limit - used).max(0.0));
        used += mass;
        total += mass * increment;
    }
    direction * total
}

/// The values of one action over its quantity range, with the fill
/// moments of its target side accumulated in the same pass.
struct Valued {
    /// The least value of each quantity over the joint command states left
    /// open (`value_action`), and the greatest.
    values: Vec<f64>,
    upper: Vec<f64>,
    /// The error bound of the value's reads of V beyond the row's own
    /// V(q, t − τ), Σ |weight| D(pair) (`LiveScan::branch`), the largest
    /// over the joint command states, and Σ_r π_r × the spread of the row's
    /// command branch values (`value_action`).
    reads: Vec<f64>,
    spread: Vec<f64>,
    /// For an embedded action (`ScanAction::embedded`): its difference from
    /// the plan without the target under one joint law.
    gain: Option<Gain>,
    forecast: RowForecast,
}

/// J(plan with the target) − J(plan without it) per quantity, both under
/// the same joint law θ of the command states and the same law of the
/// other side (#407 C, final design §7 "局部部分识别"): the least and the
/// greatest over the θ left open, the error bound of the difference's reads
/// of V (the reads common to both plans cancelled, `LiveScan::branch`), and
/// Σ_r π_r × the spread of the row's branch differences.
struct Gain {
    low: Vec<f64>,
    high: Vec<f64>,
    error: Vec<f64>,
    spread: Vec<f64>,
}

/// The vertices of the transportation polytope of the 3 × 3 couplings of
/// marginals `p` and `q` (equal totals), as joint masses by cell 3i + j: a
/// linear function of the coupling takes its extremes there. A marginal
/// with one positive state has the one coupling p_i q_j = the other
/// marginal. Otherwise every basic solution is enumerated: each spanning
/// tree of the bipartite graph of the positive states carries a unique
/// flow, solved from its leaves, which is a vertex when nonnegative.
fn couplings(p: [f64; 3], q: [f64; 3], vertices: &mut Vec<[f64; 9]>, work: &mut dyn SolverWork) -> Result<()> {
    vertices.clear();
    let positive = |masses: [f64; 3]| {
        let (mut states, mut count) = ([0_usize; 3], 0);
        for (state, &mass) in masses.iter().enumerate() {
            if mass > 0.0 {
                states[count] = state;
                count += 1;
            }
        }
        (states, count)
    };
    let ((row_states, row_count), (column_states, column_count)) = (positive(p), positive(q));
    let (rows, columns) = (&row_states[..row_count], &column_states[..column_count]);
    if rows.len() <= 1 || columns.len() <= 1 {
        let mut joint = [0.0; 9];
        for &i in rows {
            for &j in columns {
                joint[3 * i + j] = if rows.len() == 1 { q[j] } else { p[i] };
            }
        }
        vertices.push(joint);
        return Ok(());
    }
    let edges: Vec<(usize, usize)> = rows.iter().flat_map(|&i| columns.iter().map(move |&j| (i, j))).collect();
    let tree_size = rows.len() + columns.len() - 1;
    let tolerance = 64.0 * f64::EPSILON;
    let subsets = 1_u32 << edges.len();
    work.charge(usize::try_from(subsets).unwrap_or(usize::MAX))?;
    for mask in 0..subsets {
        if mask.count_ones() as usize != tree_size { continue; }
        let tree: Vec<(usize, usize)> = edges.iter().enumerate()
            .filter(|(index, _)| mask & (1 << index) != 0).map(|(_, &edge)| edge).collect();
        // Leaf elimination: a node of degree one carries its remaining
        // mass on its one edge. A tree empties every node; a set with a
        // cycle (hence not spanning) leaves nodes behind.
        let mut supply = p;
        let mut demand = q;
        let mut open = tree.clone();
        let mut joint = [0.0; 9];
        let mut negative = false;
        while !open.is_empty() {
            let degree = |node: (bool, usize), open: &[(usize, usize)]| open.iter()
                .filter(|&&(i, j)| if node.0 { i == node.1 } else { j == node.1 }).count();
            let leaf = rows.iter().map(|&i| (true, i)).chain(columns.iter().map(|&j| (false, j)))
                .find(|&node| degree(node, &open) == 1);
            let Some(leaf) = leaf else { break };
            let position = open.iter().position(|&(i, j)| if leaf.0 { i == leaf.1 } else { j == leaf.1 })
                .ok_or("coupling leaf lost its edge")?;
            let (i, j) = open.swap_remove(position);
            let flow = if leaf.0 { supply[i] } else { demand[j] };
            negative |= flow < -tolerance;
            joint[3 * i + j] = flow.max(0.0);
            supply[i] -= flow;
            demand[j] -= flow;
        }
        if !open.is_empty() || negative
            || rows.iter().any(|&i| supply[i].abs() > tolerance) || columns.iter().any(|&j| demand[j].abs() > tolerance)
        {
            continue;
        }
        if !vertices.iter().any(|known| known.iter().zip(&joint).all(|(a, b)| (a - b).abs() <= tolerance)) {
            reserve_solver_items::<[f64; 9]>(work, 1)?;
            vertices.push(joint);
        }
    }
    if vertices.is_empty() {
        return Err("Unknown: the two sides' command marginals admit no coupling".into());
    }
    Ok(())
}

/// Point fill moments of the target side's generations through the live
/// step, per quantity of the scanned generation (final design §8): with
/// F = min(Q, K) and T_k = P(K ≥ k) at each row's tails, P(fill) = Σ T_1,
/// and the prefix sums E[F] = Σ T_k and E[F²] = Σ (2k − 1) T_k, each row
/// weighted by the mass with which its generation is in the book there,
/// with the fixed generation of an amendment added to every quantity. One
/// row is one aggregate trade with one aggressor and one price: the
/// generations of one side are disjoint events of a row, so their masses add.
struct RowForecast {
    fill: f64,
    fixed: [f64; 2],
    lots: Vec<f64>,
    squared: Vec<f64>,
    upper_only: bool,
}

impl RowForecast {
    fn at(&self, offset: usize) -> FillMoments {
        let moment = |upper| Interval { lower: if self.upper_only { 0.0 } else { upper }, upper };
        FillMoments {
            probability: moment(self.fill.clamp(0.0, 1.0)),
            lots: moment(self.fixed[0] + self.lots[offset]),
            lots_squared: moment(self.fixed[1] + self.squared[offset]),
        }
    }
}

/// Coverage of one live price × quantity scan (#407 K7). A price row is
/// counted once: every legal quantity of it valued (`prices_valued`),
/// excluded by a proven upper bound (`prices_bounded`: out of every live
/// row's reach), without a legal quantity at the cut
/// (`prices_without_quantity`), without a value for want of a law or by a
/// failed computation (`prices_unknown`: no law values it, the support of
/// a joint law without a point bounds its least advantage at or below zero,
/// or its arithmetic left its domain; `Cause` tells them apart for the
/// state labels) or left unvalued when the decision
/// budget ended or because its queue lies past the held queue continuation
/// (`prices_uncovered`).
/// Unvalued rows are not rows without an advantage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveScanCoverage {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub depth_incomplete: bool,
    pub prices_valued: u32,
    pub prices_bounded: u32,
    #[serde(default, skip_serializing_if = "zero_u64")]
    pub quantities_pruned: u64,
    #[serde(default, skip_serializing_if = "zero_u64")]
    pub pair_quantities_pruned: u64,
    pub prices_uncovered: u32,
    pub quantities_valued: u64,
    /// Candidate quantities left out because their reads cross closed
    /// classes far from every boundary (`inventory::FarValues`), among the
    /// `quantities_valued`: their share is this over that.
    pub cross_class_skipped: u64,
    pub elapsed_ns: u64,
    pub prices_without_quantity: u32,
    pub prices_unknown: u32,
    /// Price rows whose legal capacity exceeds the quantities the published
    /// value lattice, the model support and the held queue continuation let
    /// the scan value.
    pub prices_support_capped: u32,
    /// The decision budget ended the scan or the selection.
    pub budget_ended: bool,
    /// The post prices of each side without an order (0 the ask, 1 the
    /// bid). Counts only: nothing reads them to value or choose.
    pub posts: [PostSideCoverage; 2],
    /// Orders whose command is in flight at the cut: valued in flight,
    /// not a target of this decision's command.
    pub orders_in_flight: u32,
    /// Two-sided plans (a first Post and the other side's Post following
    /// it) valued, of the first-leg × second-leg quantities of the two
    /// empty sides. The joint optimum over that domain is not proven.
    pub pair_quantities_valued: u64,
    pub pair_quantities_domain: u64,
}

/// What became of one side's post prices in a live scan. `prices` is every
/// covered price generated; each is in exactly one of the other counts, or
/// was left out with its reason in `Decision::omissions`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostSideCoverage {
    pub prices: u32,
    /// All legal quantities valued.
    pub valued: u32,
    /// Excluded by the proven upper bound (out of every row's reach).
    pub out_of_reach: u32,
    #[serde(default, skip_serializing_if = "zero_u32")]
    pub dominated: u32,
    /// No legal quantity: the side's capacity or inventory room is below
    /// the venue minimum at the price.
    pub no_legal_quantity: u32,
    /// Left unvalued by the deadline or the work budget.
    pub uncovered: u32,
}

/// One quote of the surface: its price and size, s·(Theo − p) (the edge of
/// a fill against Theo, ticks) and its distance behind its own side's
/// touch (ticks, negative inside the spread).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceQuote {
    pub side: i8,
    pub price_ticks: i64,
    pub lots: i64,
    pub edge_to_theo_ticks: f64,
    pub behind_touch_ticks: i64,
}

/// What the live price × quantity surface gave at the cut (#407 K7, final
/// design §11): outputs of the same scan that chose the action, derived
/// from it and recorded with the decision. None of them is a controller
/// and none enters the selection.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveSurface {
    /// The BBO mid at the cut, ticks.
    pub mid_ticks: f64,
    /// Theo: the prediction price at the cut on the step's clock, the mid
    /// plus the conditional price response Ψ(W; h) (`PointPrice`), ticks.
    pub theo_ticks: f64,
    /// E[change of the prediction price over the step], ticks.
    pub expected_change_ticks: f64,
    /// ℓ− = V(q − 1) − V(q) and ℓ+ = V(q + 1) − V(q) at the cut's remaining
    /// time, money; None at the edge of the value window.
    pub inventory_marginal: [Option<f64>; 2],
    /// κ = 2V(q) − V(q − 1) − V(q + 1), money.
    pub curvature: Option<f64>,
    /// The desired quotes after the chosen action: bid, ask.
    pub quotes: [Option<SurfaceQuote>; 2],
    /// Ask − bid of the desired quotes, and their mid less Theo, ticks.
    pub spread_ticks: Option<i64>,
    pub skew_ticks: Option<f64>,
    /// The other side's Post that the chosen first command was valued
    /// with: sent only if the next decision chooses it.
    pub follower: Option<SurfaceQuote>,
    /// J(a; follower) − J(∅; follower): what the chosen command adds under
    /// that continuation, money. Equal to its advantage without a follower.
    pub own_increment: Option<f64>,
}


/// The support of the command outcome masses that had no point law at the
/// cut (#407 K7, final design §6/§7): no point is made up for them. Every
/// candidate is valued at each end, paired with Keep/Wait at the same end,
/// and can win only with a positive advantage at every one.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutcomeSupport {
    /// The rejection share of a Post decided at this cut, [lower, upper],
    /// and how its upper end was obtained (`fill::post_rejection_support`);
    /// None when the matured own Posts give its point.
    #[serde(deserialize_with = "Option::deserialize")]
    pub post_rejection: Option<[f64; 2]>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub post_rejection_bound: Option<PostRejectionBound>,
    /// The support of the inventory at the cut when unbooked executions or
    /// protective reduce-only fills leave it undetermined, lots: every
    /// inventory in it is valued.
    #[serde(deserialize_with = "Option::deserialize")]
    pub inventory: Option<[i64; 2]>,
    /// Valuations per candidate: the ends of the two sides' supports.
    pub valuations: u32,
    /// The chosen action's value was a range over the joint command states
    /// of the two sides (no published joint law) or over the lag of the
    /// following Post's decision (no published lag law).
    pub joint_states_open: bool,
}

/// The command of one valued price row, before its plan is formed.
#[derive(Debug, Clone, Copy)]
enum RowCommand {
    Cancel { order_id: u64 },
    Post { row: PostRow },
    Amend { order_id: u64, price: i64, price_atoms: i64, filled: i64, unchanged: Option<i64> },
}

/// The positive certified advantage (IEEE bits) and the row and quantity
/// in discovery order for ties. Entries use the forecasts stored in that row.
type RankedCommand = (u64, std::cmp::Reverse<usize>, std::cmp::Reverse<usize>);

/// A Post of fixed price and quantity on the other side.
#[derive(Debug, Clone, Copy)]
struct Leg {
    side: i8,
    price: i64,
    lots: i64,
    queue: QueueRef,
}

/// A plan another plan is compared with at one end of the outcome support
/// (Keep/Wait, or the two-sided plan without its first command): its value
/// [least, greatest] over the joint command states it leaves open, and the
/// weights of its ordering error (`Valued::reads`, `Valued::spread`).
#[derive(Debug, Clone, Copy)]
struct Baseline {
    value: [f64; 2],
    reads: f64,
    spread: f64,
}

impl Baseline {
    fn of(valued: &[Valued]) -> Result<Vec<Self>> {
        valued.iter().map(|valued| Ok(Self {
            value: [*valued.values.first().ok_or("live action lacks a value")?, *valued.upper.first().ok_or("live action lacks a value")?],
            reads: *valued.reads.first().ok_or("live action lacks a value")?,
            spread: *valued.spread.first().ok_or("live action lacks a value")?,
        })).collect()
    }
}

/// [bound, floor] of a plan against Keep/Wait over the inventories of the
/// cut's support, less the least quota a command of its kind can cost: the
/// greatest and the least advantage, each at the inventory where it is
/// smallest. A candidate worth at most `plan` under every joint law, at
/// every inventory, with a quota of at least `least_quota`, has its
/// greatest advantage at some inventory at most `bound` and its least
/// advantage over the support at most `floor` (`Search::value` takes the
/// least over the inventories, so min_c (x_c − y_c − z_c) ≤ min_c (x_c − y_c)
/// − min_c z_c bounds it).
fn reach_ends(plan: &[Baseline], keep: &[Baseline], least_quota: f64) -> [f64; 2] {
    [1, 0].map(|end| plan.iter().zip(keep)
        .map(|(plan, keep)| plan.value[end] - keep.value[1 - end]).fold(f64::INFINITY, f64::min) - least_quota)
}

/// One valued price row: its command at each quantity from `lowest`; per
/// quantity the point advantage over Keep/Wait (`Search::value`), the least
/// and greatest advantage across every end of the outcome support, the
/// point value added to the same plan without the row's command, and the
/// numerical and ranking errors of each (R3 §8); the first predictions at
/// each end; and the follower it was valued with.
struct RowResult {
    peak: f64,
    interval: [f64; 2],
    command: RowCommand,
    target: SideLaw,
    lowest: i64,
    low: Vec<f64>,
    least: Vec<f64>,
    high: Vec<f64>,
    increment: Vec<f64>,
    /// ε of each quantity (`Search::errors`), at the worst end.
    error: Vec<f64>,
    forecasts: Vec<RowForecast>,
    follower: Option<Leg>,
    /// Some value of the row was a range over joint command states.
    joint_open: bool,
}

impl RowResult {
    /// The fill moments at one quantity: the point prediction, or its
    /// envelope over the ends of the outcome support.
    fn forecast(&self, offset: usize) -> Result<FillMoments> {
        envelope(self.forecasts.iter().map(|forecast| forecast.at(offset)))
    }
}

/// The envelope of fill moments valued at each end of the outcome support.
fn envelope(mut moments: impl Iterator<Item = FillMoments>) -> Result<FillMoments> {
    let mut all = moments.next().ok_or("no fill moments to enclose")?;
    for next in moments {
        all.probability = all.probability.hull(next.probability);
        all.lots = all.lots.hull(next.lots);
        all.lots_squared = all.lots_squared.hull(next.lots_squared);
    }
    Ok(all)
}

/// The quota cost of one kind of plan at each inventory of the cut's
/// support (`ControlInputs::quota`): (the plan's requests, its first
/// command beyond the plan without it), [lower, upper] each.
type PlanQuota = Result<Vec<[[f64; 2]; 2]>>;

fn zero_u64(value: &u64) -> bool { *value == 0 }
fn zero_u32(value: &u32) -> bool { *value == 0 }

/// One branch contains all quantities of one command at one price.
/// A following Post changes both the value and the incremental-send gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SurfaceBranch {
    side: i8,
    price: i64,
    amend: Option<u64>,
    follower: Option<(i64, i64, QueueRef)>,
}

#[derive(Debug, Clone, Copy)]
struct RowCertificate {
    domain: (i64, i64, QueueRef),
    interval: [f64; 2],
    quota: [f64; 2],
    now_ns: u64,
}

#[derive(Debug, Default)]
pub(crate) struct SurfaceHistory {
    dependencies: String,
    continuation: std::sync::Weak<kernel::QueueContinuationLaw>,
    rows: std::collections::HashMap<SurfaceBranch, RowCertificate>,
    // Old scores only order work. They have no authority at a new cut.
    preferred: [[Option<i64>; 2]; 3],
}

/// The running state of one live search.
struct Search<'s, 'a> {
    scan: &'s LiveScan<'a>,
    /// The ends of the outcome support each candidate is valued at.
    starting_inventories: &'s [i64],
    /// Keep/Wait at each end.
    keep: Vec<Baseline>,
    /// The largest D of an adjacent pair over the decision's value window
    /// (`PointValueStrip::step_error`), for the decision's record only: the
    /// gate charges every read at its own pair.
    step_error: f64,
    /// The share error of the command sides Keep/Wait reads its states
    /// from (`LiveScan::side_discretization`).
    keep_discretization: f64,
    /// The nearest unsigned candidate: (Â − ε, Â, ε by part).
    nearest: Option<(f64, f64, [f64; 2])>,
    /// Candidates whose greatest advantage is below −ε where ε is an
    /// empirical estimate (`LiveScan::certified` false).
    uncertified_negative: usize,
    /// Rows left without a value by cause: [for want of a law, by an
    /// arithmetic failure] (`Cause::Model`, `Cause::Numerical`); the first
    /// commands of two-sided plans count too.
    unvalued: [u32; 2],
    results: Vec<RowResult>,
    ranked: std::collections::BinaryHeap<RankedCommand>,
    coverage: LiveScanCoverage,
    /// Possible positive advantages within their error ε: they order
    /// nothing (`LiveStatus::numerical_unresolved`).
    unresolved: usize,
    /// Candidates compared with a baseline that is itself a range by the
    /// declared relaxation min J_a − max J_0 (`Search::value`), and the
    /// largest slack of it: the baseline's own width.
    relaxed: (usize, f64),
    /// The support of the cut's inventory and the lots every order
    /// generation already obliges: with a candidate's quantities, the
    /// inventories its reads can reach (`inventory::FarValues`).
    inventories: std::ops::RangeInclusive<i64>,
    obligated: i64,
    /// The slowest price row so far: a row is started only with more time
    /// than that left.
    slowest: std::time::Duration,
    open: bool,
}

impl Search<'_, '_> {
    /// ε_num of an action difference (#407 B, R3 §9 "误差与不确定性分类",
    /// §11): the bound on the numerical error of Â = Ĵ(a) − Ĵ(a_0) under
    /// the one declared model, as [value, command]:
    /// - value: the reads of V that do not cancel between the two plans.
    ///   Both read V(q, t − τ_r) with weight one at every row, the same
    ///   state at the same time, so its error cancels; every other read is
    ///   an adjacent value difference with a weight, bounded at its own
    ///   pair by D_k (`PointValueStrip::step_error`: the band and chord of
    ///   the time interpolation, the calendar's truncation and quadrature,
    ///   the reference solve's forward error and the rounding; D_k holds at
    ///   every time of the decision's window, so reads at different times
    ///   are each charged and never set against one another). `value` is
    ///   Σ |weight| D_k over the reads left: for an embedded action the
    ///   reads common to it and the plan without its target, the same
    ///   lots of the same law at the same times from the same inventory,
    ///   are already cancelled (`Gain::error`); otherwise each plan's own
    ///   reads (`Valued::reads`), nothing assumed to cancel.
    /// - command: a share of a command state read from a thinned answer
    ///   law is off by at most `discretization` (`LiveScan::
    ///   side_discretization`), which moves at most that mass between two
    ///   branches of a row, for each of two shares, and never more than
    ///   the whole row: min(1, 2d) × the spread of the row's branches.
    /// Not in ε: the support of a local law without a point (the rejection
    /// share, the joint laws of command states and of the two sides' later
    /// fills, the follower's lag) is in the least and greatest advantage
    /// themselves; the statistical error of an identified model only labels
    /// the ranking (`LiveStatus::ranking_unproven`); the drift of the
    /// reference between two publications (ReferenceDrift) decides its
    /// applicability and renewal, not a live sign; the published V is the
    /// value of the declared reduced model at its representative market, and
    /// no bound against a full-state target is claimed here; obligations and
    /// authorizations bound the legal domain before any value is read.
    fn errors(&self, value: f64, spread: f64, discretization: f64) -> [f64; 2] {
        action_error(value, spread, discretization)
    }

    /// Value one price row over its whole quantity range within the
    /// decision budget and keep the result. When the budget has ended the
    /// row is recorded as uncovered and the rows valued so far stand.
    /// `follower` is the other side's following Post with the plan without
    /// a first command at each end. `quota` is the quota cost of the plan
    /// (`PlanQuota`); Unknown leaves the row unvalued with its reason.
    #[allow(clippy::too_many_arguments)]
    fn value(
        &mut self, action: ScanAction, command: RowCommand, follower: Option<Leg>,
        quota: &PlanQuota, label: &dyn Fn() -> String, decision: &mut Decision, work: &mut dyn SolverWork,
    ) -> Result<()> {
        let quotas = match quota {
            Ok(quotas) => quotas,
            Err(reason) => {
                // No request-quota law prices the plan at this cut.
                self.coverage.prices_unknown += u32::from(follower.is_none());
                self.unvalued[0] += 1;
                decision.omissions.push((label(), format!("request quota: {reason}")));
                return Ok(());
            }
        };
        if !self.open || work.time_left().is_some_and(|left| left <= self.slowest) {
            self.open = false;
            self.coverage.budget_ended = true;
            // An unvalued two-sided plan shows in the pair coverage.
            self.coverage.prices_uncovered += u32::from(follower.is_none());
            return Ok(());
        }
        let begun = std::time::Instant::now();
        let count = usize::try_from(i128::from(*action.lots.end()) - i128::from(*action.lots.start()) + 1)
            .map_err(|_| "live quantity range overflow")?;
        let rank_width = self.ranked.len().saturating_add(count);
        let rank_steps = usize::BITS - rank_width.leading_zeros();
        // Admit the stored result and the comparisons for inserting and
        // consuming it while the scan still has resources.
        let result = (|| {
            work.charge(count.saturating_mul((rank_steps as usize).saturating_mul(2).saturating_add(1))).spent()?;
            reserve_solver_buffers(work, &[
                (count.saturating_mul(10), std::mem::size_of::<f64>()),
                (count, std::mem::size_of::<RankedCommand>()),
                (1, std::mem::size_of::<RowResult>()),
            ]).spent()?;
            self.ranked.try_reserve(count).map_err(|reason| Unvalued {
                cause: Cause::Budget, reason: format!("Unknown: inventory solver resource admission stopped: live ranking allocation failed: {reason}"),
            })?;
            self.results.try_reserve(1).map_err(|reason| Unvalued {
                cause: Cause::Budget, reason: format!("Unknown: inventory solver resource admission stopped: live row allocation failed: {reason}"),
            })?;
            self.scan.value_inventories(&action, self.starting_inventories, work)
        })();
        self.scan.end_price_row();
        self.slowest = self.slowest.max(begun.elapsed());
        match result {
            Ok(valued) => {
                let count = valued.first().map_or(0, |valued| valued.values.len());
                let infinite = |value: f64| vec![value; count];
                let (mut low, mut least_all, mut high, mut increment) =
                    (infinite(f64::INFINITY), infinite(f64::INFINITY), infinite(f64::NEG_INFINITY), infinite(f64::INFINITY));
                // ε each quantity must beat, at the worst end (`errors`).
                let (mut budget, mut increment_budget) = (infinite(0.0), infinite(0.0));
                let mut parts = vec![[0.0_f64; 2]; count];
                // The advantage over Keep/Wait and the value the first
                // command adds to the plan without it, each [least,
                // greatest] over the support left open, with its ε.
                //
                // The same θ (#407 C, R3 §7 "局部部分识别"): the least
                // advantage is inf_θ [J_a(θ) − J_0(θ)] over one θ for both
                // plans. An embedded action carries exactly that against
                // the plan without its target (`Gain`): a single Post
                // against Keep/Wait, the first Post of a two-sided plan
                // against the follower alone. A baseline that is a point
                // (Wait, or one order with a point command law) has no θ of
                // its own, and min J_a − J_0 is the same infimum.
                //
                // Otherwise (a Cancel or an Amend beside another order, the
                // baseline holding both): the action replaces the target's
                // law, no published law couples the replaced order's joint
                // law with the other side to the kept one's, and no coupling
                // is made up for them. The comparison is the declared
                // conservative relaxation min_θ J_a − max_θ' J_0 ≤ inf_θ
                // [J_a(θ) − J_0(θ)], rectangular in the two plans' unknowns;
                // its slack, at most the baseline's own width max J_0 −
                // min J_0, is recorded (`Search::relaxed`).
                let read = self.scan.side_discretization(&action.target)?[0].max(self.scan.side_discretization(&action.other)?[0]);
                let read_keep = self.keep_discretization;
                let compare = |corner: usize, valued: &Valued, offset: usize| -> Result<([f64; 2], [f64; 2], [f64; 2], [f64; 2])> {
                    let [quota, own_quota] = *quotas.get(corner).ok_or("request quota lacks an inventory of the support")?;
                    let keep = self.keep[corner];
                    let against = |baseline: &Baseline| (
                        [valued.values[offset] - baseline.value[1], valued.upper[offset] - baseline.value[0]],
                        self.errors(valued.reads[offset] + baseline.reads, valued.spread[offset] + baseline.spread, read.max(read_keep)),
                    );
                    let embedded = valued.gain.as_ref().map(|gain| (
                        [gain.low[offset], gain.high[offset]], self.errors(gain.error[offset], gain.spread[offset], read),
                    ));
                    // Against Keep/Wait: the plan without the target of a
                    // single embedded Post.
                    let (advantage, error) = match (embedded, follower) {
                        (Some(gain), None) => gain,
                        _ => against(&keep),
                    };
                    // Against the plan without the first command.
                    let (added, added_error) = embedded.unwrap_or((advantage, error));
                    Ok(([advantage[0] - quota[1], advantage[1] - quota[0]], [added[0] - own_quota[1], added[1] - own_quota[0]],
                        error, added_error))
                };
                let all = &valued;
                let mut relaxed = 0.0_f64;
                for (corner, valued) in all.iter().enumerate() {
                    let keep = self.keep[corner];
                    if valued.gain.is_none() || follower.is_some() {
                        relaxed = relaxed.max(keep.value[1] - keep.value[0]);
                    }
                    for offset in 0..count {
                        let (advantage, added, error, added_error) = compare(corner, valued, offset)?;
                        least_all[offset] = least_all[offset].min(advantage[0]);
                        increment[offset] = increment[offset].min(added[0]);
                        high[offset] = high[offset].max(advantage[1]);
                        if error.iter().sum::<f64>() > budget[offset] || corner == 0 {
                            parts[offset] = error;
                        }
                        budget[offset] = budget[offset].max(error.iter().sum());
                        increment_budget[offset] = increment_budget[offset].max(added_error.iter().sum());
                        low[offset] = low[offset].min(advantage[0]);
                    }
                }
                if relaxed > 0.0 {
                    self.relaxed = (self.relaxed.0 + count, self.relaxed.1.max(relaxed));
                }
                match follower {
                    Some(_) => self.coverage.pair_quantities_valued += count as u64,
                    None => {
                        self.coverage.prices_valued += 1;
                        self.coverage.quantities_valued += count as u64;
                    }
                }
                // A quantity whose reads cross closed classes far from every
                // boundary has no finite-horizon constant: left out alone.
                let others = action.other.generations().map(|generation| generation.lots).max().unwrap_or(0)
                    + match action.target { SideLaw::Amend { old, .. } => old.lots, _ => 0 };
                let mut peak = f64::NEG_INFINITY;
                let mut interval = [f64::INFINITY, f64::NEG_INFINITY];
                for offset in 0..count {
                    let reach = (*action.lots.start() + offset as i64 + others).saturating_add(self.obligated);
                    if self.scan.values.crosses_class(self.inventories.start().saturating_sub(reach)..=self.inventories.end().saturating_add(reach)) {
                        self.coverage.cross_class_skipped += 1;
                        decision.omissions.push((format!("{}-{}", label(), *action.lots.start() + offset as i64),
                            "across closed classes far from every boundary: no finite-horizon constant".into()));
                        low[offset] = f64::NEG_INFINITY;
                        increment[offset] = f64::NEG_INFINITY;
                        interval = [f64::NEG_INFINITY, f64::INFINITY];
                        continue;
                    }
                    let advantage = least_all[offset];
                    peak = peak.max(advantage);
                    if self.scan.certified {
                        if advantage.is_finite() && high[offset].is_finite() && budget[offset].is_finite() {
                            interval[0] = interval[0].min((advantage - budget[offset]).next_down());
                            interval[1] = interval[1].max((high[offset] + budget[offset]).next_up());
                        } else {
                            interval = [f64::NEG_INFINITY, f64::INFINITY];
                        }
                    }
                    if exceeds_error(advantage, budget[offset]) && exceeds_error(increment[offset], increment_budget[offset]) {
                        self.ranked.push((advantage.to_bits(), std::cmp::Reverse(self.results.len()), std::cmp::Reverse(offset)));
                    } else if high[offset] + budget[offset] > 0.0 {
                        // Within ε of a possible positive advantage, the
                        // greatest end included: its sign is not known.
                        self.unresolved += 1;
                        let margin = advantage - budget[offset];
                        if margin.is_finite() && self.nearest.is_none_or(|(known, ..)| margin > known) {
                            self.nearest = Some((margin, advantage, parts[offset]));
                        }
                    } else if !self.scan.certified {
                        // Below −ε by an empirical estimate only: no more a
                        // proven sign than a positive one beyond it.
                        self.uncertified_negative += 1;
                    }
                }
                self.results.push(RowResult {
                    peak, interval,
                    command, target: action.target, lowest: *action.lots.start(), low, least: least_all, high, increment, error: budget,
                    joint_open: valued.iter().any(|valued| valued.values != valued.upper),
                    forecasts: valued.into_iter().map(|valued| valued.forecast).collect(),
                    follower,
                });
            }
            Err(Unvalued { cause, reason }) => {
                // The row is left out under its own cause (R3 §11).
                let row = u32::from(follower.is_none());
                match cause {
                    Cause::Budget => {
                        self.open = false;
                        self.coverage.budget_ended = true;
                        self.coverage.prices_uncovered += row;
                    }
                    Cause::Coverage => self.coverage.prices_uncovered += row,
                    Cause::Model => {
                        self.coverage.prices_unknown += row;
                        self.unvalued[0] += 1;
                    }
                    Cause::Numerical => {
                        self.coverage.prices_unknown += row;
                        self.unvalued[1] += 1;
                    }
                }
                decision.omissions.push((label(), reason));
            }
        }
        Ok(())
    }
}

/// What a finished live search found, for its state labels (`live_status`).
struct StatusFacts {
    /// A legal candidate exceeded ε for its advantage and its increment.
    chosen: bool,
    /// ε is a certified bound (`LiveScan::certified`).
    certified: bool,
    ranking_unproven: bool,
    search_incomplete: bool,
    model_unidentified: bool,
    /// Candidates within ε of a possible positive advantage.
    unresolved: usize,
    /// Candidates below −ε where ε is an empirical estimate.
    uncertified_negative: usize,
}

/// The six state labels of a live decision (R3 §11), each on its own
/// condition; a positive advantage can stand beside an unproven ranking and
/// an incomplete search.
/// - positive_economic_advantage: a candidate exceeds a certified ε. One
///   that exceeds an empirical ε is positive by that estimate only.
/// - numerical_unresolved: some candidate's sign is not known: within ε, or
///   on either side of an ε that is not certified.
/// - no_positive_edge: every candidate was covered, valued under an
///   identified model, and is not positive beyond a certified ε. It is
///   never reported where a sign rests on an estimate, the search is
///   incomplete or a law is missing.
fn live_status(facts: &StatusFacts) -> LiveStatus {
    let empirical = facts.chosen && !facts.certified;
    LiveStatus {
        positive_economic_advantage: facts.chosen && facts.certified,
        ranking_unproven: facts.ranking_unproven,
        search_incomplete: facts.search_incomplete,
        model_unidentified: facts.model_unidentified,
        numerical_unresolved: facts.unresolved > 0 || empirical || (!facts.certified && facts.uncertified_negative > 0),
        no_positive_edge: !facts.chosen && facts.certified && !facts.search_incomplete && !facts.model_unidentified
            && facts.unresolved == 0,
    }
}

/// [value, command] of `Search::errors`: the reads of V the two plans do
/// not share, and min(1, 2d) × the branch spread.
fn action_error(value: f64, spread: f64, discretization: f64) -> [f64; 2] {
    [value, (2.0 * discretization).min(1.0) * spread]
}

/// Â − ε_num > 0 (R3 §11): an advantage orders a command only beyond the
/// bound on its computation error; within it the sign is not known and the
/// candidate is `numerical_unresolved`, never a proven zero.
fn exceeds_error(advantage: f64, error: f64) -> bool {
    advantage.is_finite() && error.is_finite() && advantage > error
}

/// Whether the published values reach every read of V a live decision at
/// `remaining` seconds left can make: its review, `review_seconds` (this
/// decision's own, ending by the publication's review end),
/// then the queue law's reads after it (`QueueServiceLaw::after_review_seconds`).
/// The publication covers them through its validity
/// (`InventoryPolicy::finite_horizon_values`); past it, at the end of that
/// validity, the decision is Unknown before any candidate is generated.
fn published_values_reach(
    values: &super::inventory::InventoryValues, queue_law: Option<&kernel::QueueServiceLaw>, remaining: f64,
    review_seconds: f64,
) -> Result<()> {
    let after = queue_law.and_then(kernel::QueueServiceLaw::after_review_seconds).unwrap_or(0.0);
    let low = (remaining - review_seconds - after).max(0.0);
    if !values.covers_times(low, remaining) {
        return Err(format!(
            "Unknown: the published values reach [{:.3}, …] s left, the live reads need [{low:.3}, {remaining:.3}]: the publication's validity is ending",
            values.first_node()));
    }
    Ok(())
}

/// Value the live actions at the current cut and choose (#407 K7):
/// `J(a) = Σ_r π_r [R_r(a) + V(q', t − τ_r) + U(z')]` from the cut's public
/// rows under the point law, the point command and FIFO laws, the published
/// values V and the published queue service law for the queue value U of
/// every remainder: the value of the published continuation policy from the
/// order's state at the step's end to the no-order state
/// (`LiveScan::remainder_law`), the same policy and kernel the reference
/// values b and V with. Every candidate is that one finite-horizon total,
/// compared with the legal Keep/Wait of the same cut; the winner is the
/// first sendable command of the plan with the largest `J(a) − J(Keep/Wait)`
/// less its request quota, sent only when that advantage exceeds the
/// ordering error of the published values and command laws.
///
/// Legal domain. Price rows come straight from the cut: the venue's passive
/// range and filters, the depth coverage, the own obligations, each side's
/// capacity from the reconciled margin, the mandate and the orders and
/// commands in flight (`ControlInputs`), and the requests every window
/// still admits. Quantities are the whole legal interval of a row within
/// the published value lattice; nothing is clipped to a size, spread or
/// share of capital.
///
/// Orders in flight. An order whose command is unresolved keeps its
/// obligation and is valued by the node of its command conditioned on the
/// time already in flight (`kernel::InventoryReview::command_nodes_at_age`):
/// a Post by its acceptance and answer, a Cancel by its confirmation, an
/// Amend by both generations. It is not the target of another command (the
/// venue's answer to the first decides which generation exists), and its
/// side takes no Post (one order per side). The other side is valued and
/// can be sent. Quantity that no order accounts for and protective
/// reduce-only fills leave the inventory of the cut within a support: every
/// inventory in it is valued.
///
/// Outcome supports. A Post rejection share ρ without a point law has an
/// interval support [ρ_lo, ρ_hi] (`fill::post_rejection_support`), and a
/// candidate's lower value holds at every ρ inside it, not only at its
/// ends: the minimum over couplings is convex in the marginals and can lie
/// inside (final design §17). A single new Post beside a fixed other side
/// is linear in its per-row acceptance masses, and those masses are one
/// linear program over every allocation whose total acceptance lies in
/// [1 − ρ_hi, 1 − ρ_lo] (`allocate_acceptance`), so its minimum is over the
/// whole support at once. Every other plan takes, per row, the Fréchet
/// acceptance interval over the whole support (`new_post_acceptance`) and
/// a bound linear in each side's marginal (`relaxed_row_bounds`), valid at
/// every marginal of that interval. Keep/Wait sends no Post and does not
/// depend on ρ (`Decision::outcome_support` records the support).
///
/// Order. Keep/Wait, then Cancel of each resting order, then the Posts of
/// each empty side (the side that reduces inventory first, each side from
/// the opposite touch outward), then amendments, then two-sided plans.
///
/// Scan and bounds. A price row is built once and all its legal quantities
/// follow from one prefix pass per live row (`LiveScan::branch`). No
/// quantity range is ended early: the marginal of a lot is not monotone in
/// general (the value differences are arbitrary), so no concavity is
/// claimed. Two exclusions rest on a bound: a Post at a price outside every
/// row's reach never fills in the step or under its continuation while it
/// spends a request and margin, so its value is at most Keep/Wait's; an
/// Amend to such a price is worth at most its in-flight old generation
/// alone, which is valued once. When the budget ends, the rows fully valued
/// so far stand and the rest are recorded as uncovered.
///
/// Two sides. With both sides empty the candidates are sendable sequences:
/// the first Post a at this cut and the other side's Post b at the next
/// decision (`SideLaw::Following`: b is in the book at a row only by its
/// command node, else it rests from the row's end if accepted; never assumed
/// resting or synchronous). J(a; b) is the joint value of that sequence:
/// one aggregate fills one side, each side's fills move the net inventory
/// the other's later fills start from, and the margin is that of both. A
/// plan is sendable only when its first command adds value under the same
/// continuation, J(a; b) − J(∅; b) > 0, beside J(a; b) − J(Keep/Wait) > 0:
/// a first command that adds nothing is never sent for the sake of the
/// second. Per first side, b is the other side's best single Post (a warm
/// start, valued jointly, not spliced); the joint optimum over both legs is
/// not proven and the coverage says so.
#[allow(clippy::too_many_arguments)]
fn score_live_candidates(
    inputs: &ControlInputs<'_>,
    model: &Model,
    control: &super::snapshot::ControlSnapshot,
    queue_law: Option<&kernel::QueueServiceLaw>,
    opportunities: &super::inventory::OpportunityLaw,
    review_ns: u64,
    horizon: f64,
    working: &DesiredState,
    decision: &mut Decision,
    work: &mut dyn SolverWork,
    check_reachable: &dyn Fn(&DesiredState) -> Result<()>,
    quote_legal: &dyn Fn(&Plan, u64) -> Result<()>,
    revalue: Option<&CandidateKind>,
    history: Option<&std::sync::Mutex<SurfaceHistory>>,
) -> Result<()> {
    let started = std::time::Instant::now();
    let continuation = control.active_continuation();
    let boundary = &continuation.inventory_boundary;
    let values = control.inventory_values.as_ref();
    let constraints = &control.constraints;
    constraints.validate()?;
    let lots = inputs.inventory_lots;
    let lattice = *values.lots().first().ok_or("empty inventory lattice")?
        ..=*values.lots().last().ok_or("empty inventory lattice")?;
    let remaining_ns = continuation.operating_end_ns.checked_sub(inputs.now_ns)
        .ok_or("live decision follows the operating end")?;
    let remaining = remaining_ns as f64 / 1e9;
    published_values_reach(values, queue_law, remaining, horizon)?;
    let probe = KernelInput {
        now_ns: inputs.now_ns,
        law: &model.market,
        execution: &model.execution,
        memory_h: &inputs.memory_h,
        features: &inputs.features,
        touch: inputs.touch.clone(),
        horizon_seconds: horizon,
        money_per_lot_tick: inputs.money_per_lot_tick,
        mark_variation: continuation.mark_variation()?,
        price_response: continuation.price_response(),
    };
    // The public first-arrival law of this cut, shared by every action.
    let mut review = kernel::InventoryReview::new(&probe, continuation.operating_end_ns, review_ns, work)?;
    // The review is cut at the first calendar boundary inside it (final
    // design §10): the operating end, and the opening of a Funding
    // settlement window still ahead. The kernel's truncated branch holds
    // the state to that boundary, and V(q, t − v) there is the calendar
    // value: the terminal one at the operating end, the one that carries
    // the settlement before a Funding window. The rows hold no inventory
    // inside a settlement window.
    let mut until = probe.horizon_seconds.min(remaining);
    for cash in boundary.funding.iter().filter(|cash| cash.remaining_seconds < remaining) {
        let opening = remaining - cash.earliest_remaining_seconds;
        if !(opening > 0.0) {
            return Err("Unknown: live review starts inside a Funding settlement window".into());
        }
        // Strictly before the window opens, in binary64.
        until = until.min(opening.next_down());
    }
    if !(until > 0.0) {
        return Err("Unknown: no review time remains before a calendar boundary".into());
    }
    let rows = review.live_point_rows_until(until, work)?;
    // The command laws (#407 K2/K3). New Posts use the acceptance support
    // directly, without a point effect clock synthesized from receipts.
    let clock = super::fill::CommandClock::of(&model.execution);
    let rejection = clock.post_rejection();
    let nodes = review.command_nodes(&clock, &rows, work)?;
    // The nodes of every command in flight at the cut, at its age.
    let mut aged: Vec<(u64, kernel::CommandNodes)> = Vec::new();
    for command in &inputs.pending {
        let age = inputs.now_ns.saturating_sub(command.since_ns) as f64 / 1e9;
        if age > 0.0 && !aged.iter().any(|(bits, _)| *bits == age.to_bits()) {
            reserve_solver_items::<(u64, kernel::CommandNodes)>(work, 1)?;
            aged.push((age.to_bits(), review.command_nodes_at_age(&clock, &rows, age, work)?));
        }
    }
    let review = &review;
    let review_ms = started.elapsed().as_secs_f64() * 1e3;
    let longest = rows.iter().map(|row| row.support_upper_seconds).fold(0.0, f64::max);
    // Without the published queue service law and its continuation no
    // order remainder has a value: never treat it as worthless.
    let law = queue_law.filter(|law| law.market_parameters_sha256 == review.market_parameters_sha256())
        .ok_or("Unknown: no published queue service law values order remainders")?;
    // The economic orders: a protective reduce-only order is not one (its
    // possible fills are in the inventory support), but it holds its side.
    let resting: Vec<&OrderBelief> = inputs.orders.iter()
        .filter(|order| order.remaining_lots > 0 && !order.reduce_only).collect();
    let protected_sides: Vec<i8> = inputs.orders.iter()
        .filter(|order| order.remaining_lots > 0 && order.reduce_only).map(|order| order.side).collect();
    for command in &inputs.pending {
        if !resting.iter().any(|order| order.order_id == command.order_id) {
            return Err("Unknown: a command in flight has no order with a remainder at the cut".into());
        }
    }
    let in_flight = |order: &OrderBelief| inputs.pending.iter().any(|command| command.order_id == order.order_id);
    // The largest own order this cut can hold: the support and the
    // exchange cap bound it only above the funded gross domain.
    let own_lots = model.support.maximum_order_lots
        .min(inputs.contract.limits.max_quantity / inputs.lot_atoms)
        .min(i64::from(continuation.maximum_gross_lots));
    // The queue positions the orders of this cut need the continuation to
    // cover (ask, bid): every order behind its belief and the new
    // generation of a command in flight behind its level. A candidate's
    // new generation names its own positions where the scan values it
    // (`held_lots`): a price no row reaches is bounded without a read.
    let mut need = [0_i64; 2];
    for order in &resting {
        let side = usize::from(order.side > 0);
        if let Some(belief) = &order.queue_ahead {
            need[side] = need[side].max(belief.deepest().saturating_add(order.remaining_lots));
        }
        for command in inputs.pending.iter().filter(|command| command.order_id == order.order_id) {
            let entry = match (command.operation, command.amend) {
                (CommandOperation::Amend, Some((price, total))) => Some((price, total.saturating_sub(order.filled_lots))),
                (CommandOperation::Post, _) if order.queue_ahead.is_none() => Some((order.price_ticks, order.remaining_lots)),
                _ => None,
            };
            if let Some((price, lots)) = entry && let Some(ahead) = others_depth_lots(inputs, order.side, price) {
                need[side] = need[side].max(ahead.saturating_add(lots));
            }
        }
    }
    // The table held with the law, read as it is: nothing is solved on the
    // decision worker (R3 §4, fast and slow paths; §11). What the cut needs past it is named to the
    // thread that owns the solves (`State::solve_requested_queue_cover`)
    // and read at a later cut; until then the positions past the held
    // table have no value, and whatever reads them is left out by name.
    let (published, completed) = review.queue_continuation_held(law)?;
    let Some(published) = published else {
        // A law read back from the WAL or a checkpoint: its table is
        // solved to the law's own limits, or deeper where this cut needs.
        let limits = law.removal.position_limits;
        review.request_queue_cover(law, [need[0].max(limits[0]), need[1].max(limits[1])]);
        return Err("Unknown: the published queue service law holds no solved continuation yet (requested, not solved on the decision worker)".into());
    };
    // The deepest position each side's held table values (ask, bid); None
    // where it values every position.
    let covered = [0, 1].map(|side| published.sides[side].covered_to());
    let lacking = (0..2).any(|side| !published.sides[side].covers(need[side]));
    if lacking {
        review.request_queue_cover(law, need);
        decision.omissions.push(("queue-continuation".into(), format!(
            "held to positions ask {:?} bid {:?}, this cut's orders need ask {} bid {}: the positions past it are requested from the solving thread and unvalued at this cut",
            covered[0], covered[1], need[0], need[1])));
    }
    // A free resting order without a queue law at this cut cannot be kept
    // on a valuation; it is cancelled, and nothing else is decided until
    // the cancel is confirmed (one command per decision). An order still
    // entering its queue (its effect time, or the depth update after it,
    // has not arrived) gets its law from the next committed messages: the
    // decision waits for it (Unknown, no command).
    // A free order whose queue lies past the held table while the solve to
    // its own side and depth is still owed (requested above, not yet
    // published) is in the same place: its law
    // arrives with that solve. What another order or a candidate row asked
    // for has no part in it. Once a solve to its depth has ended short of
    // it, the order has no law and is cancelled below; that cancel needs no
    // valuation and is not held back by another order's wait.
    let owed = |order: &OrderBelief| order.queue_ahead.as_ref().is_some_and(|belief| {
        let side = usize::from(order.side > 0);
        let position = belief.deepest().saturating_add(order.remaining_lots);
        !published.sides[side].covers(position) && position > completed[side]
    });
    let lawless = resting.iter().filter(|order| !in_flight(order) && !owed(order)).find_map(|order| match &order.queue_ahead {
        None if !order.queue_entering => Some((*order, "resting order lost its queue law")),
        Some(belief) if !published.sides[usize::from(order.side > 0)].covers(belief.deepest().saturating_add(order.remaining_lots)) =>
            Some((*order, "resting order's queue lies beyond the queue continuation")),
        _ => None,
    });
    if let Some((order, reason)) = lawless {
        if !inputs.cancel_allowed || inputs.request_headroom == 0 || inputs.admitted(CommandOperation::Cancel) == Some(0) {
            return Err(format!("Unknown: {reason}, and no cancel can be sent at this cut").into());
        }
        let key = OrderKey { id: order.order_id, generation: order.generation };
        let candidate = Candidate {
            label: format!("protect-cancel-{}", order.order_id), kind: CandidateKind::Cancel { order_id: order.order_id },
            plan: Plan { commands: vec![Command { id: inputs.next_command_id, after_ack: Vec::new(), action: Action::Cancel { key } }] },
            risk_increasing: false, requests: 1,
        };
        let desired = working.propose(inputs, &candidate)?;
        check_reachable(&desired)?;
        quote_legal(&candidate.plan, review_ns)?;
        if desired.plan_from(working, inputs, inputs.next_command_id)? != candidate.plan {
            return Err("protective cancel differs from its desired transition".into());
        }
        eprintln!("live scoring: {} (model missing: {reason})", candidate.label);
        decision.omissions.push(("queue-law".into(), format!("Unknown: {reason}")));
        decision.economic_qualification = EconomicQualification::QueueLawMissing;
        decision.choice = Choice::Candidate(decision.evaluated.len());
        decision.evaluated.push(Evaluated {
            candidate, score: Interval::point(0.0), elapsed_seconds: Interval::point(horizon), rows: 0,
            command_fill_forecast: None, forecast_label: None,
        });
        decision.desired_state = Some(desired);
        return Ok(());
    }
    if resting.iter().any(|order| order.queue_ahead.is_none() && order.queue_entering) {
        return Err("Unknown: a resting order is still entering its queue".into());
    }
    // The decision waits for the owed solve (Unknown, no command): the
    // baseline Keep reads the remainder of this order, whose positions have
    // no value yet, so no candidate of either side has a baseline to be
    // compared with.
    if resting.iter().any(|order| !in_flight(order) && owed(order)) {
        return Err("Unknown: a resting order's queue lies past the held queue continuation (requested, not solved on the decision worker)".into());
    }
    let unallocated = inputs.unallocated.clone().map_err(|reason| -> String { reason })?;
    let inventories = lots.checked_add(unallocated[0]).ok_or("inventory support overflow")?
        ..=lots.checked_add(unallocated[1]).ok_or("inventory support overflow")?;
    if !inventories.clone().all(|inventory| lattice.contains(&inventory)) {
        return Err("Unknown: the support of the cut's inventory leaves the published value lattice".into());
    }
    // The inventories any action can reach through the step and the
    // remainder's later fills: every order generation and the largest new
    // quantity on each side. A resting remainder follows the Keep policy
    // after the live review; its fills take V(q', t − τ) at their
    // conditional mean fill times, which lie within the tables' longest
    // mean fill time (`QueueContinuationLaw::fill_seconds`). Past the
    // operating end V is its terminal boundary. A Funding settlement inside
    // that window is read as V's own jump there (final design §10): the
    // strip reads V below a settlement node at its left limit
    // (`PointValueStrip::value`), and the jump of a value difference, the
    // settlement cash of one lot, is inside the strip's chord bound for a
    // fill time on either side.
    let mut obligated: i64 = resting.iter().map(|order| order.remaining_lots).sum();
    for command in &inputs.pending {
        if let (Some((_, total)), Some(order)) = (command.amend, resting.iter().find(|order| order.order_id == command.order_id)) {
            obligated = obligated.saturating_add(total.saturating_sub(order.filled_lots).max(0));
        }
    }
    let reach = own_lots.saturating_mul(2).saturating_add(obligated);
    let window = inventories.start().saturating_sub(reach).max(*lattice.start())
        ..=inventories.end().saturating_add(reach).min(*lattice.end());
    let after_review = published.fill_seconds.max(law.in_flight_seconds);
    let earliest = (remaining - longest - after_review).max(0.0);
    let strip = values.point_strip(window.clone(), earliest, remaining, work)?;
    reserve_solver_items::<f64>(work, usize::try_from(window.end() - window.start()).map_err(|_| "inventory window overflow")?)?;
    let proved: Option<Vec<f64>> = (*window.start()..*window.end()).map(|low| strip.proved_step_error(low..=low + 1)).collect();
    let certified = proved.is_some();
    let steps = proved.unwrap_or_else(|| (*window.start()..*window.end()).map(|low| strip.step_error(low..=low + 1)).collect());
    let expected_seconds: f64 = rows.iter().map(|row| row.probability * row.elapsed_seconds).sum();
    // The Core's queue beliefs of the orders, each with the others'
    // displayed lots of its level at the cut.
    let mut beliefs = Vec::with_capacity(resting.len());
    let mut held = Vec::with_capacity(resting.len());
    for order in &resting {
        held.push(order.queue_ahead.clone().map(|belief| {
            beliefs.push((belief, others_depth_lots(inputs, order.side, order.price_ticks)
                .or(order.queue_track.as_ref().and_then(|track| track.others_level_lots))));
            QueueRef::Held(beliefs.len() - 1)
        }));
    }
    let scan = LiveScan {
        review,
        rows,
        continuation: published,
        pmfs: review.service_pmfs()?,
        values: strip,
        clock,
        nodes,
        aged,
        rejection_ends: [rejection.share.lower, rejection.share.upper],
        refusal_tail: Default::default(),
        contract: inputs.contract,
        touch: inputs.touch.clone(),
        inventory: std::cell::Cell::new(lots),
        money_per_lot_tick: inputs.money_per_lot_tick,
        fee: super::reward::MakerFee::new(inputs.contract, inputs.now_ns)?,
        risk_weight: constraints.running_risk,
        request_weight: constraints.resources[super::reward::REQUESTS],
        capital_weight: constraints.resources[super::reward::CAPITAL_SECONDS],
        remaining,
        expected_seconds,
        removal: model.execution.queue_removal.as_ref(),
        beliefs,
        fill_residual: &model.execution.fill_price_residual,
        queues: Default::default(),
        tails: Default::default(),
        flights: Default::default(), lots: Default::default(), flowns: Default::default(),
        reference_ticks: review.point_reference_ticks()?,
        capital: Default::default(),
        mark_tick: inputs.touch.margin_mark_atoms.div_euclid(inputs.tick_atoms),
        value_base: *window.start(),
        row_values: Default::default(),
        curvatures: Default::default(),
        remainders: Default::default(),
        joints: Default::default(),
        folds: Default::default(),
        steps,
        certified,
        statistical: Default::default(),
    };
    // A new generation joins the back of its level: the others' displayed
    // lots there are ahead of it.
    let entry_queue = |side: i8, price: i64| -> Result<QueueRef> {
        others_depth_lots(inputs, side, price).map(QueueRef::Back)
            .ok_or_else(|| "Unknown: candidate price has no queue coverage".into())
    };
    // The most lots of a new generation at the back of `queue` whose last
    // position the held continuation values.
    let held_lots = |side: i8, queue: QueueRef| match (covered[usize::from(side > 0)], queue) {
        (Some(covered), QueueRef::Back(ahead)) => covered.saturating_sub(ahead),
        _ => i64::MAX,
    };
    // Name the positions of `lots` behind `queue` to the solving thread.
    let request_cover = |side: i8, queue: QueueRef, lots: i64| {
        if let QueueRef::Back(ahead) = queue {
            let mut need = [0; 2];
            need[usize::from(side > 0)] = ahead.saturating_add(lots);
            review.request_queue_cover(law, need);
        }
    };
    let slots = std::cell::Cell::new(0_u32);
    let slot = || {
        slots.set(slots.get() + 1);
        slots.get()
    };
    let generation = |order: ScanOrder, lots: i64, life: Life| Generation { slot: slot(), order, lots, life };
    // Every own order at the cut as its side's law through the step. A
    // resting order without a command is free: Keep, Cancel or Amend. An
    // order whose command is in flight follows that command's node at its
    // age and is no target here.
    let mut sides = [SideLaw::Empty, SideLaw::Empty];
    // (order, its queue at the cut) of the free orders.
    let mut free: Vec<(&OrderBelief, ScanOrder)> = Vec::new();
    let mut orders_in_flight = 0_u32;
    for (order, held) in resting.iter().zip(&held) {
        let index = usize::from(order.side > 0);
        if !matches!(order.side, -1 | 1) || !matches!(sides[index], SideLaw::Empty) {
            return Err("Unknown: more than one own order on a side".into());
        }
        let mut commands = inputs.pending.iter().filter(|command| command.order_id == order.order_id);
        let command = commands.next();
        if commands.next().is_some() {
            return Err("Unknown: an order has more than one command in flight".into());
        }
        let belief = || -> Result<QueueRef> { held.ok_or_else(|| "Unknown: resting order has no queue belief".into()) };
        let at = |queue, age| ScanOrder { side: order.side, price: order.price_ticks, queue, age };
        sides[index] = match command {
            None if order.resting && !order.command_pending => {
                let scan_order = at(belief()?, 0.0);
                free.push((*order, scan_order));
                SideLaw::One(generation(scan_order, order.remaining_lots, Life::Resting))
            }
            None => return Err("Unknown: an order that is not resting has no command in flight".into()),
            Some(command) => {
                orders_in_flight += 1;
                let age = inputs.now_ns.saturating_sub(command.since_ns) as f64 / 1e9;
                match command.operation {
                    // Confirmed resting while its Post is still unresolved:
                    // it rests at its belief.
                    CommandOperation::Post if order.resting && held.is_some() =>
                        SideLaw::One(generation(at(belief()?, age), order.remaining_lots, Life::Resting)),
                    CommandOperation::Post => SideLaw::One(generation(
                        at(entry_queue(order.side, order.price_ticks)?, age), order.remaining_lots, Life::Posted)),
                    CommandOperation::Cancel =>
                        SideLaw::One(generation(at(belief()?, age), order.remaining_lots, Life::Cancelling)),
                    CommandOperation::Amend => {
                        let (price, total) = command.amend.ok_or("Unknown: an amendment in flight lacks its request")?;
                        let requested = total.checked_sub(order.filled_lots).filter(|lots| *lots > 0)
                            .ok_or("Unknown: an amendment in flight requests no remainder")?;
                        SideLaw::Amend {
                            new: generation(ScanOrder { side: order.side, price, queue: entry_queue(order.side, price)?, age },
                                requested, Life::Amended),
                            old: generation(at(belief()?, age), order.remaining_lots, Life::AmendInFlight),
                        }
                    }
                }
            }
        };
    }
    let side_of = |side: i8| sides[usize::from(side > 0)];
    let fixed_range = |law: &SideLaw| law.variable().map_or(0..=0, |generation| generation.lots..=generation.lots);

    // Value every inventory of the support: value need not be monotone or
    // convex in inventory. Each pass already spans the command support.
    let rejection_unknown = rejection.bound.is_some();
    let width = usize::try_from(inventories.end() - inventories.start() + 1).map_err(|_| "inventory support overflow")?;
    reserve_solver_items::<i64>(work, width)?;
    let starting_inventories = inventories.clone().collect::<Vec<_>>();
    let starting_inventories = starting_inventories.as_slice();
    if rejection_unknown || width > 1 {
        decision.outcome_support = Some(OutcomeSupport {
            post_rejection: rejection_unknown.then_some([rejection.share.lower, rejection.share.upper]),
            post_rejection_bound: rejection.bound,
            inventory: (width > 1).then_some([*inventories.start(), *inventories.end()]),
            valuations: width as u32,
            joint_states_open: false,
        });
    }
    // Far from every boundary a difference across closed classes is not
    // known (`inventory::FarValues`): a baseline that reads one leaves the
    // decision Unknown; a candidate that reads one is left out alone.
    if scan.values.crosses_class(inventories.start().saturating_sub(obligated)..=inventories.end().saturating_add(obligated)) {
        return Err("Unknown: the baseline reads a value difference across closed classes far from every boundary (no finite-horizon constant)".into());
    }
    // Baseline: Keep what rests or is in flight, or Wait.
    let first = resting.first().map_or(1, |order| order.side);
    let baseline = scan.value_inventories(&ScanAction {
        target: side_of(first), lots: fixed_range(&side_of(first)), other: side_of(-first), requests: 0.0, transient: false, embedded: false,
    }, starting_inventories, work)?;
    decision.evaluated[0].candidate.label = if resting.is_empty() { "wait".into() } else { "keep".into() };
    decision.evaluated[0].elapsed_seconds = Interval::point(expected_seconds);
    decision.evaluated[0].command_fill_forecast = (!resting.is_empty())
        .then(|| envelope(baseline.iter().map(|valued| valued.forecast.at(0)))).transpose()?;
    let keep = Baseline::of(&baseline)?;
    let keep_q = keep[0].value[0];
    // The resting order on the other side of an order's step, for the
    // forecast label.
    let other_order = |order_id: u64, side: i8| resting.iter()
        .find(|order| order.order_id != order_id && order.side == -side)
        .and_then(|order| side_of(order.side).variable().map(|generation| (order.order_id, generation)));
    if let Some(order) = resting.first() {
        let label = scan.forecast_label(Some(order.order_id), &side_of(first), order.remaining_lots, other_order(order.order_id, order.side), work);
        decision.evaluated[0].forecast_label = label.unwrap_or_else(|reason| {
            decision.omissions.push(("forecast-label".into(), reason.reason));
            None
        });
    }
    // A revaluation (#409 M4, final design §12/§17): the baseline and the
    // one action a frozen decision chose, on the same rows, laws and ends
    // of the outcome support as above, built exactly as the scan below
    // builds that action; [Q(baseline), Q(action)] at the end where the
    // action's advantage is least.
    if let Some(kind) = revalue {
        let held = |order_id: u64| free.iter().find(|(order, _)| order.order_id == order_id)
            .ok_or_else(|| -> String { "Unknown: the revalued order does not rest free at the cut".into() });
        let action = match *kind {
            CandidateKind::Keep => None,
            CandidateKind::Cancel { order_id } => {
                let (order, scan_order) = held(order_id)?;
                Some(ScanAction {
                    target: SideLaw::One(generation(*scan_order, order.remaining_lots, Life::Cancelling)),
                    lots: order.remaining_lots..=order.remaining_lots, other: side_of(-order.side), requests: 1.0, transient: false,
                    embedded: false,
                })
            }
            CandidateKind::Post { side, price_ticks, lots: quote_lots } => Some(ScanAction {
                target: SideLaw::One(generation(ScanOrder { side, price: price_ticks, queue: entry_queue(side, price_ticks)?, age: 0.0 },
                    quote_lots, Life::Posted)),
                lots: quote_lots..=quote_lots, other: side_of(-side), requests: 1.0, transient: false, embedded: false,
            }),
            CandidateKind::Amend { order_id, price_ticks, total_lots } => {
                let (order, scan_order) = held(order_id)?;
                let remaining = total_lots - order.filled_lots;
                Some(ScanAction {
                    target: SideLaw::Amend {
                        new: generation(ScanOrder { side: order.side, price: price_ticks, queue: entry_queue(order.side, price_ticks)?, age: 0.0 },
                            remaining, Life::Amended),
                        old: generation(*scan_order, order.remaining_lots, Life::AmendInFlight),
                    },
                    lots: remaining..=remaining, other: side_of(-order.side), requests: 1.0, transient: false, embedded: false,
                })
            }
        };
        let pair = match action {
            Some(action) => {
                let chosen = Baseline::of(&scan.value_inventories(&action, starting_inventories, work)?)?;
                chosen.iter().zip(&keep).map(|(chosen, keep)| [keep.value[1], chosen.value[0]])
                    .min_by(|a, b| (a[1] - a[0]).total_cmp(&(b[1] - b[0]))).ok_or("revaluation has no end")?
            }
            None => [keep_q, keep_q],
        };
        decision.revaluation = Some(pair);
        return Ok(());
    }
    let mut search = Search {
        scan: &scan, starting_inventories, keep: keep.clone(),
        step_error: scan.values.step_error(window.clone()),
        keep_discretization: scan.side_discretization(&side_of(first))?[0].max(scan.side_discretization(&side_of(-first))?[0]),
        nearest: None, uncertified_negative: 0, unvalued: [0; 2],
        results: Vec::new(), ranked: Default::default(),
        coverage: LiveScanCoverage { quantities_valued: 1, orders_in_flight, ..LiveScanCoverage::default() },
        unresolved: 0, relaxed: (0, 0.0), inventories: inventories.clone(), obligated,
        slowest: std::time::Duration::ZERO, open: true,
    };
    // The final Diff needs storage for one command at a time. Admit it
    // before the search can use up its computation budget.
    reserve_live_candidate_storage(work, 1)?;

    // The quota cost of each kind of plan (`ControlInputs::quota`) at each
    // inventory of the support, the same for every price and quantity of
    // the decision: (the plan's requests, its first command beyond the plan
    // without it). Each window's W(·, τ) is solved once per inventory from
    // the published opportunity law there.
    let mut quotas: [PlanQuota; 4] = [Ok(Vec::new()), Ok(Vec::new()), Ok(Vec::new()), Ok(Vec::new())];
    for inventory in inventories.clone() {
        let law = opportunities.from_inventory(inventory)
            .ok_or_else(|| "Unknown: the inventory lies outside the published opportunity law".to_string());
        let tables = inputs.quota_tables(&law, work);
        let single = |operation: CommandOperation, work: &mut dyn SolverWork| -> Result<[[f64; 2]; 2]> {
            let tables = tables.as_ref().map_err(|reason| -> String { reason.clone() })?;
            inputs.quota(tables, operation, 0, 1, work).map(|cost| [cost, cost])
        };
        let costs = [
            single(CommandOperation::Cancel, work),
            single(CommandOperation::Post, work),
            single(CommandOperation::Amend, work),
            tables.as_ref().map_err(|reason| -> String { reason.clone() }).and_then(|tables| {
                Ok([inputs.quota(tables, CommandOperation::Post, 0, 2, work)?, inputs.quota(tables, CommandOperation::Post, 1, 1, work)?])
            }),
        ];
        for (quota, cost) in quotas.iter_mut().zip(costs) {
            match (quota.as_mut(), cost) {
                (Ok(costs), Ok(cost)) => costs.push(cost),
                (Ok(_), Err(reason)) if solver_resource_exhausted(&reason) => return Err(reason),
                (Ok(_), Err(reason)) => *quota = Err(reason),
                (Err(_), _) => {}
            }
        }
    }
    let [cancel_quota, post_quota, amend_quota, pair_quota] = quotas;

    // Cancel each free resting order (#407 K6/K7): one request; the order
    // rests and can fill at its queue until the cancel is effective, and
    // the queue continuation Keep holds for its remainder is lost.
    if inputs.cancel_allowed && inputs.request_headroom > 0 && inputs.admitted(CommandOperation::Cancel) != Some(0) {
        for (order, scan_order) in &free {
            let cancelling = generation(*scan_order, order.remaining_lots, Life::Cancelling);
            let order_id = order.order_id;
            search.value(ScanAction {
                target: SideLaw::One(cancelling), lots: order.remaining_lots..=order.remaining_lots,
                other: side_of(-order.side), requests: 1.0, transient: false, embedded: false,
            }, RowCommand::Cancel { order_id }, None, &cancel_quota, &|| format!("cancel-{order_id}"), decision, work)?;
        }
    }
    // The reach of each side: a price neither at or inside the cut touch
    // nor at or inside its own side's touch after any row is never served
    // in the step or by its remainder's queue continuation.
    let reach_bid = scan.rows.iter().map(|row| row.bid_after_ticks).fold(inputs.touch.bid_ticks, i64::min);
    let reach_ask = scan.rows.iter().map(|row| row.ask_after_ticks).fold(inputs.touch.ask_ticks, i64::max);
    let reaches = |side: i8, price: i64| if side > 0 { price >= reach_bid } else { price <= reach_ask };
    // Extra exposure a side may add within the published value lattice.
    let room = |side: i8| if side > 0 {
        lattice.end().saturating_sub(inputs.reachable_inventory_lots[1])
    } else {
        inputs.reachable_inventory_lots[0].saturating_sub(*lattice.start())
    };
    let capacity = |side: i8| if side > 0 { inputs.bid_lots } else { inputs.ask_lots };
    let post_legal = |row: &PostRow, lots: i64| row.certified || row.legal(inputs, lots).unwrap_or(false);
    let command_id = inputs.next_command_id;
    let executable = |result: &RowResult, offset: usize| -> Result<Option<(Candidate, Result<DesiredState>)>> {
        let quantity = result.lowest + offset as i64;
        let candidate = match result.command {
            RowCommand::Cancel { order_id } => {
                let key = free.iter().find(|(order, _)| order.order_id == order_id)
                    .map(|(order, _)| OrderKey { id: order.order_id, generation: order.generation })
                    .ok_or("cancelled order left the cut")?;
                Some(Candidate {
                    label: format!("cancel-{order_id}"), kind: CandidateKind::Cancel { order_id },
                    plan: Plan { commands: vec![Command { id: command_id, after_ack: Vec::new(), action: Action::Cancel { key } }] },
                    risk_increasing: false, requests: 1,
                })
            }
            RowCommand::Post { row } => post_legal(&row, quantity)
                .then(|| post_candidate(row.side, row.price, quantity, inputs.next_order_id, command_id)),
            RowCommand::Amend { order_id, price, price_atoms, filled, unchanged } => {
                let (order, _) = free.iter().find(|(order, _)| order.order_id == order_id)
                    .ok_or("amended order left the cut")?;
                let total_lots = quantity + filled;
                let legal = unchanged != Some(total_lots) && total_lots.checked_mul(inputs.lot_atoms)
                    .is_some_and(|atoms| inputs.contract.limits.check(price_atoms, atoms, false).is_ok());
                let key = OrderKey { id: order.order_id, generation: order.generation };
                let new_generation = key.generation.checked_add(1).ok_or("order generation overflow")?;
                legal.then(|| Candidate {
                    label: format!("amend-{order_id}-{price}-{total_lots}"),
                    kind: CandidateKind::Amend { order_id, price_ticks: price, total_lots },
                    plan: Plan { commands: vec![Command { id: command_id, after_ack: Vec::new(),
                        action: Action::Amend { key, new_generation, price, total_lots } }] },
                    risk_increasing: true, requests: 1,
                })
            }
        };
        let Some(candidate) = candidate else { return Ok(None) };
        let legal = working.propose(inputs, &candidate).and_then(|desired| {
            check_reachable(&desired)?;
            quote_legal(&candidate.plan, review_ns)?;
            if desired.plan_from(working, inputs, command_id)? != candidate.plan {
                return Err("live command differs from its desired transition".into());
            }
            Ok(desired)
        });
        Ok(Some((candidate, legal)))
    };
    // Posts on each empty side, the side that reduces inventory first,
    // from the opposite touch outward. `follower` is the other side's Post
    // that follows (its law and the plan without a first command). Returns
    // the side's best single Post.
    let first_side: i8 = if lots > 0 { -1 } else { 1 };
    // Preview/replay can run beside the live worker. Contention is a cold search.
    let mut held_history = history.and_then(|slot| slot.try_lock().ok());
    let preferred = held_history.as_ref().map_or([[None; 2]; 3], |h| h.preferred);
    let mut previous = std::collections::HashMap::new();
    // Without an old order, time enters a single Post through its relative
    // review and the calendar reads. Each lot has at most one immediate
    // and one remainder read of weight <= 1; Wait has neither. Changing
    // the time of both reads costs at most 2Q times their oscillation.
    let calendar = if resting.is_empty() && held_history.is_some() {
        scan.values.marginal_clock_bound()
    } else { None };
    if let Some(h) = held_history.as_mut() {
        if scan.certified {
            let order_depths: Vec<_> = resting.iter().map(|o| others_depth_lots(inputs, o.side, o.price_ticks)).collect();
            let amend_depths: Vec<_> = inputs.pending.iter().filter_map(|c| {
                let (price, _) = c.amend?;
                let order = resting.iter().find(|o| o.order_id == c.order_id)?;
                Some(others_depth_lots(inputs, order.side, price))
            }).collect();
            let dependencies = crate::joint::controller::fingerprint(&(
                (&decision.model_sha256, &decision.basis_sha256, calendar.is_none().then_some(inputs.now_ns),
                 (review_ns - inputs.now_ns, until.to_bits(), calendar.map(|(epoch, width)| (epoch, width.to_bits()))),
                 &inputs.touch, &inputs.memory_h, &inputs.features, &inputs.orders, &inputs.pending),
                (&inventories, lots, &window, order_depths, amend_depths, inputs.money_per_lot_tick,
                 inputs.tick_atoms, inputs.lot_atoms, inputs.contract),
            ))?;
            if h.dependencies == dependencies && h.continuation.ptr_eq(&std::sync::Arc::downgrade(&scan.continuation)) {
                previous = std::mem::take(&mut h.rows);
            }
            h.dependencies = dependencies;
            h.continuation = std::sync::Arc::downgrade(&scan.continuation);
        }
        h.rows.clear();
    }
    let next_rows = std::cell::RefCell::new(std::collections::HashMap::new());
    let leading = std::cell::Cell::new([[None::<(f64, i64)>; 2]; 3]);
    let floor = std::cell::Cell::new(0.0_f64); // Keep/Wait is always feasible here.
    let pruned_upper = std::cell::Cell::new(f64::NEG_INFINITY);
    let pruned_single = std::cell::Cell::new([0_u64; 2]);
    let quota_range = |quota: &PlanQuota| quota.as_ref().ok().and_then(|costs| {
        let mut range = [f64::INFINITY, f64::NEG_INFINITY];
        for [cost, _] in costs {
            if !cost.iter().all(|x| x.is_finite()) { return None }
            range[0] = range[0].min(cost[0]);
            range[1] = range[1].max(cost[1]);
        }
        Some(range)
    });
    let post_cost = quota_range(&post_quota);
    let pair_cost = quota_range(&pair_quota);
    let amend_cost = quota_range(&amend_quota);
    let value_branch = |search: &mut Search<'_, '_>, action: ScanAction, command, follower: Option<Leg>,
                        quota: &PlanQuota, costs: Option<[f64; 2]>, seed_floor: f64,
                        decision: &mut Decision, work: &mut dyn SolverWork| -> Result<()> {
        let target = action.target.variable().ok_or("variable quote row has no target")?;
        let (side, price) = (target.order.side, target.order.price);
        let key = SurfaceBranch { side, price, amend: match command {
            RowCommand::Amend { order_id, .. } => Some(order_id), _ => None,
        }, follower: follower.map(|leg| (leg.price, leg.lots, leg.queue)) };
        let domain = (*action.lots.start(), *action.lots.end(), target.order.queue);
        let n = (domain.1 - domain.0 + 1) as u64;
        let i = usize::from(side > 0);
        let kind = if follower.is_some() { 2 } else { usize::from(key.amend.is_some()) };
        if let Some((old, costs)) = previous.get(&key).filter(|c| c.domain == domain).zip(costs) {
            // Every corner subtracts a quota in this envelope; outward rounding
            // encloses removal of the old subtraction and the new subtraction.
            let clock = if old.now_ns == inputs.now_ns { 0.0 }
                else if follower.is_none() && key.amend.is_none() && resting.is_empty() {
                    calendar.map_or(f64::INFINITY, |(_, width)| (2.0 * (domain.1 as f64).next_up() * width).next_up())
                } else { f64::INFINITY };
            let upper = (((old.interval[1].next_up() + old.quota[1]).next_up() - costs[0]).next_up() + clock).next_up();
            if upper < floor.get().min(seed_floor) {
                if follower.is_some() {
                    search.coverage.pair_quantities_pruned = search.coverage.pair_quantities_pruned.saturating_add(n);
                } else {
                    search.coverage.prices_bounded = search.coverage.prices_bounded.saturating_add(1);
                    search.coverage.quantities_pruned = search.coverage.quantities_pruned.saturating_add(n);
                    if key.amend.is_none() {
                        search.coverage.posts[i].dominated = search.coverage.posts[i].dominated.saturating_add(1);
                        let mut counts = pruned_single.get();
                        counts[i] += n;
                        pruned_single.set(counts);
                    }
                }
                pruned_upper.set(pruned_upper.get().max(upper));
                next_rows.borrow_mut().insert(key, *old);
                return Ok(());
            }
        }
        let index = search.results.len();
        search.value(action, command, follower, quota, &|| format!("{}-{side}-{price}",
            if key.amend.is_some() { "amend" } else { "post" }), decision, work)?;
        let Some(result) = search.results.get(index) else { return Ok(()) };
        let best = result.peak;
        let mut leaders = leading.get();
        if best.is_finite() && leaders[kind][i].is_none_or(|(value, _)| best > value) {
            leaders[kind][i] = Some((best, price));
            leading.set(leaders);
        }
        if scan.certified {
            if let Some(quota) = costs.filter(|_| result.interval[1].is_finite()) {
                next_rows.borrow_mut().insert(key, RowCertificate { domain, interval: result.interval, quota, now_ns: inputs.now_ns });
            }
            if let Some(&(_, std::cmp::Reverse(at), std::cmp::Reverse(offset))) = search.ranked.peek() {
                let leader = &search.results[at];
                let lower = (leader.low[offset] - leader.error[offset]).next_down();
                if lower > floor.get() && executable(leader, offset)?.is_some_and(|(_, legal)| legal.is_ok()) {
                    floor.set(lower);
                }
            }
        }
        Ok(())
    };
    let scan_posts = |side: i8, follower: Option<(Leg, SideLaw)>, search: &mut Search<'_, '_>,
                          decision: &mut Decision, work: &mut dyn SolverWork| -> Result<Option<(f64, Leg)>> {
        let mut best: Option<(f64, Leg)> = None;
        let room = room(side).min(own_lots);
        let variable_slot = slot();
        let post = usize::from(side > 0);
        let live = (if side > 0 { reach_bid } else { reach_ask }, room, preferred[if follower.is_some() { 2 } else { 0 }][post]);
        let visited = visit_post_rows(inputs, model, side, true, true, Some(live), work, &mut |row, work| {
            let maximum = row.max_lots.min(room);
            let support_capped = capacity(side).is_some_and(|capacity| capacity.min(inputs.contract.limits.max_quantity / inputs.lot_atoms) > maximum);
            if follower.is_none() {
                search.coverage.posts[post].prices = search.coverage.posts[post].prices.saturating_add(1);
                if support_capped {
                    search.coverage.prices_support_capped = search.coverage.prices_support_capped.saturating_add(1);
                }
                if maximum < row.minimum {
                    search.coverage.prices_without_quantity = search.coverage.prices_without_quantity.saturating_add(1);
                    search.coverage.posts[post].no_legal_quantity = search.coverage.posts[post].no_legal_quantity.saturating_add(1);
                    return Ok(true);
                }
                // Out of reach it fills nothing and its remainder is
                // cancelled at the next decision (−ν_r ≤ 0) while it spends
                // a request and margin over the step: Q ≤ Q(Keep/Wait).
                if !reaches(side, row.price) {
                    search.coverage.prices_bounded = search.coverage.prices_bounded.saturating_add(1);
                    search.coverage.posts[post].out_of_reach = search.coverage.posts[post].out_of_reach.saturating_add(1);
                    return Ok(true);
                }
            } else if maximum < row.minimum || !reaches(side, row.price) {
                // Such a first command adds nothing to the plan without it.
                return Ok(true);
            }
            if !search.open {
                search.coverage.prices_uncovered = search.coverage.prices_uncovered.saturating_add(u32::from(follower.is_none()));
                search.coverage.posts[post].uncovered = search.coverage.posts[post].uncovered.saturating_add(u32::from(follower.is_none()));
                return Ok(false);
            }
            let price = row.price;
            let queue = match entry_queue(side, price) {
                Ok(queue) => queue,
                Err(reason) => {
                    search.coverage.prices_uncovered += u32::from(follower.is_none());
                    search.coverage.posts[post].uncovered += u32::from(follower.is_none());
                    decision.omissions.push((format!("post-{side}-{price}"), reason));
                    return Ok(true);
                }
            };
            // The quantities whose last lot the held continuation values.
            let held_lots = held_lots(side, queue);
            if held_lots < maximum {
                request_cover(side, queue, maximum);
            }
            if held_lots < maximum && follower.is_none() {
                decision.omissions.push((format!("post-{side}-{price}"), if held_lots < row.minimum {
                    format!("every quantity of {}..={maximum} ends past the held queue continuation (requested): unvalued at this cut", row.minimum)
                } else {
                    format!("quantities above {held_lots} of {}..={maximum} end past the held queue continuation (requested): unvalued at this cut", row.minimum)
                }));
                if held_lots < row.minimum {
                    search.coverage.prices_uncovered += 1;
                    search.coverage.posts[post].uncovered += 1;
                } else if !support_capped {
                    search.coverage.prices_support_capped += 1;
                }
            }
            if held_lots < row.minimum {
                return Ok(true);
            }
            let maximum = maximum.min(held_lots);
            let target = Generation {
                slot: variable_slot, order: ScanOrder { side, price, queue, age: 0.0 }, lots: maximum, life: Life::Posted,
            };
            let valued_before = search.results.len();
            let (valued, uncovered) = (search.coverage.prices_valued, search.coverage.prices_uncovered);
            value_branch(search, ScanAction {
                target: SideLaw::One(target), lots: row.minimum..=maximum,
                other: follower.map_or(side_of(-side), |(_, law)| law),
                requests: if follower.is_some() { 2.0 } else { 1.0 }, transient: true, embedded: true,
            }, RowCommand::Post { row }, follower.map(|(leg, _)| leg),
                if follower.is_some() { &pair_quota } else { &post_quota },
                if follower.is_some() { pair_cost } else { post_cost },
                if follower.is_none() { best.map_or(f64::NEG_INFINITY, |(v, _)| v) } else { f64::INFINITY },
                decision, work)?;
            if follower.is_none() {
                search.coverage.posts[post].valued = search.coverage.posts[post].valued.saturating_add(search.coverage.prices_valued - valued);
                search.coverage.posts[post].uncovered = search.coverage.posts[post].uncovered.saturating_add(search.coverage.prices_uncovered - uncovered);
            }
            if let (None, Some(result)) = (follower, search.results.get(valued_before)) {
                for (offset, &value) in result.low.iter().enumerate() {
                    let lots = row.minimum + offset as i64;
                    if best.is_none_or(|(known, _)| value > known) && post_legal(&row, lots) {
                        best = Some((value, Leg { side, price, lots, queue }));
                    }
                }
            }
            Ok(search.open)
        })?;
        if visited.budget_ended {
            search.open = false;
            search.coverage.budget_ended = true;
            decision.omissions.push((format!("post-{side}"), "the decision budget ended during price enumeration".into()));
        }
        if follower.is_none() {
            // Covered prices whose venue minimum exceeds the side's capacity.
            search.coverage.depth_incomplete |= !visited.complete && !visited.budget_ended && search.open;
            search.coverage.prices_bounded = search.coverage.prices_bounded.saturating_add(visited.bounded);
            search.coverage.prices_support_capped = search.coverage.prices_support_capped.saturating_add(visited.capped);
            search.coverage.posts[post].out_of_reach = visited.bounded;
            search.coverage.posts[post].prices = search.coverage.posts[post].prices.saturating_add(visited.bounded);
            search.coverage.prices_without_quantity = search.coverage.prices_without_quantity.saturating_add(visited.without_quantity);
            search.coverage.posts[post].prices = search.coverage.posts[post].prices.saturating_add(visited.without_quantity);
            search.coverage.posts[post].no_legal_quantity = search.coverage.posts[post].no_legal_quantity.saturating_add(visited.without_quantity);
            search.coverage.prices_uncovered = search.coverage.prices_uncovered.saturating_add(visited.uncovered);
            search.coverage.posts[post].prices = search.coverage.posts[post].prices.saturating_add(visited.uncovered);
            search.coverage.posts[post].uncovered = search.coverage.posts[post].uncovered.saturating_add(visited.uncovered);
        }
        Ok(best)
    };
    let mut best_single: [Option<(f64, Leg)>; 2] = [None, None];
    for side in [first_side, -first_side] {
        if matches!(side_of(side), SideLaw::Empty) && !protected_sides.contains(&side) {
            best_single[usize::from(side > 0)] = scan_posts(side, None, &mut search, decision, work)?;
        }
    }
    // Amendments of each free resting order. The new generation joins the
    // back of its level (the venue requeues every Modify). Out of reach it
    // fills nothing and its remainder is cancelled at the next decision
    // (−ν_r ≤ 0), so its value is at most that of the in-flight old
    // generation alone, with the same request. A nonpositive bound excludes
    // it even if every higher-ranked candidate fails the final legality check.
    for (order, scan_order) in &free {
        let passive = passive_price_ticks(inputs, order.side);
        let (true, Some(_), true) = (inputs.amend_allowed, capacity(order.side),
            inputs.request_headroom > 0 && inputs.admitted(CommandOperation::Amend) != Some(0))
        else { continue };
        let Some(covered) = covered_price_ticks(inputs, order.side, &passive) else {
            search.coverage.depth_incomplete |= !passive.is_empty();
            continue;
        };
        search.coverage.depth_incomplete |= !passive.is_empty() && covered != passive;
        let old = generation(*scan_order, order.remaining_lots, Life::AmendInFlight);
        let other = side_of(-order.side);
        // The bound on the point advantage (the point end of each inventory
        // of the support, R3 §8), less the least quota of an amendment over
        // the support.
        let least_quota = amend_quota.as_ref().ok()
            .map(|costs| costs.iter().map(|cost| cost[0][0]).fold(f64::INFINITY, f64::min));
        // [bound, floor]: the greatest and the least advantage of the old
        // generation in flight alone, at the inventory of the support where
        // each is smallest. An amendment to a price out of reach is worth at
        // most that plan under every joint law, so its greatest advantage is
        // at most `bound` and its least advantage at most `floor`.
        let alone = scan.value_inventories(&ScanAction {
            target: SideLaw::One(old), lots: old.lots..=old.lots, other, requests: 1.0, transient: false, embedded: false,
        }, starting_inventories, work).ok().and_then(|valued| Baseline::of(&valued).ok())
            .filter(|_| scan.certified).zip(least_quota).map(|(values, quota)| {
                let mut plan = values;
                for (a, b) in plan.iter_mut().zip(&keep) {
                    // Allow the entire branch spread when bounding a command
                    // share, including that of the removed generation.
                    let error = ((a.reads + b.reads).next_up() + (a.spread + b.spread).next_up()).next_up();
                    a.value = a.value.map(|v| (v + error).next_up());
                }
                reach_ends(&plan, &keep, quota)
            });
        let (bound, floor) = (alone.map(|ends| ends[0]), alone.map(|ends| ends[1]));
        let mut unsigned = 0_u32;
        let variable_slot = slot();
        let minimum_total = order.filled_lots.checked_add(1).ok_or("amend total overflow")?;
        let total = order.filled_lots.checked_add(order.remaining_lots).ok_or("amend total overflow")?;
        let maximum_total = own_lots.min(total.saturating_add(room(order.side)));
        let mut range = covered;
        if bound.is_some_and(|v| v <= 0.0) || floor.is_some_and(|v| v <= 0.0) {
            let (lo, hi) = (*range.start(), *range.end());
            let tail = if order.side > 0 { lo..=hi.min(reach_bid.saturating_sub(1)) } else { lo.max(reach_ask.saturating_add(1))..=hi };
            if bound.is_some_and(|v| v <= 0.0) {
                search.coverage.prices_bounded = search.coverage.prices_bounded.saturating_add(tick_count(&tail));
            } else {
                unsigned = tick_count(&tail);
                search.coverage.prices_unknown = search.coverage.prices_unknown.saturating_add(unsigned);
                search.unvalued[0] = search.unvalued[0].saturating_add(unsigned);
            }
            range = if order.side > 0 { lo.max(reach_bid)..=hi } else { lo..=hi.min(reach_ask) };
        }
        let mut remaining = i128::from(*range.end()) - i128::from(*range.start()) + 1;
        for price in price_order(range, order.side > 0, [Some(order.price_ticks), preferred[1][usize::from(order.side > 0)]]) {
            if search.open {
                if let Err(reason) = work.charge(1) {
                    if !solver_resource_exhausted(&reason) { return Err(reason); }
                    search.open = false;
                    search.coverage.budget_ended = true;
                    decision.omissions.push((format!("amend-{}", order.order_id), reason));
                }
            }
            if !search.open {
                let unvisited = u32::try_from(remaining).unwrap_or(u32::MAX);
                search.coverage.prices_uncovered = search.coverage.prices_uncovered.saturating_add(unvisited);
                break;
            }
            remaining -= 1;
            if !reaches(order.side, price) && bound.is_some_and(|bound| bound <= 0.0) {
                search.coverage.prices_bounded = search.coverage.prices_bounded.saturating_add(1);
                continue;
            }
            // Not proven without an advantage, but none of its quantities
            // can be signed: the least advantage of each, over the joint
            // laws the two sides leave open, is at most `floor`. The row is
            // left unvalued for want of a point law, and says so.
            if !reaches(order.side, price) && floor.is_some_and(|floor| floor <= 0.0) {
                search.coverage.prices_unknown = search.coverage.prices_unknown.saturating_add(1);
                unsigned += 1;
                continue;
            }
            let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("amend price overflow")?;
            let minimum = inputs.contract.minimum_post_lots(price_atoms)?.max(minimum_total);
            // Counted, never silent: no legal total at this price (the
            // venue minimum above the room and the largest order), or no
            // queue coverage to value the new generation from.
            if maximum_total < minimum {
                search.coverage.prices_without_quantity = search.coverage.prices_without_quantity.saturating_add(1);
                continue;
            }
            let queue = match entry_queue(order.side, price) {
                Ok(queue) => queue,
                Err(reason) => {
                    search.coverage.prices_uncovered += 1;
                    decision.omissions.push((format!("amend-{}-{price}", order.order_id), reason));
                    continue;
                }
            };
            let held_total = held_lots(order.side, queue).saturating_add(order.filled_lots);
            if held_total < maximum_total {
                request_cover(order.side, queue, maximum_total - order.filled_lots);
                decision.omissions.push((format!("amend-{}-{price}", order.order_id), if held_total < minimum {
                    format!("every total of {minimum}..={maximum_total} ends past the held queue continuation (requested): unvalued at this cut")
                } else {
                    format!("totals above {held_total} of {minimum}..={maximum_total} end past the held queue continuation (requested): unvalued at this cut")
                }));
                if held_total < minimum {
                    search.coverage.prices_uncovered += 1;
                    continue;
                }
                search.coverage.prices_support_capped += 1;
            }
            let maximum_total = maximum_total.min(held_total);
            let new = Generation {
                slot: variable_slot, order: ScanOrder { side: order.side, price, queue, age: 0.0 },
                lots: maximum_total - order.filled_lots, life: Life::Amended,
            };
            let order_id = order.order_id;
            value_branch(&mut search, ScanAction {
                target: SideLaw::Amend { new, old }, lots: minimum - order.filled_lots..=maximum_total - order.filled_lots,
                other, requests: 1.0, transient: true, embedded: false,
            }, RowCommand::Amend {
                order_id, price, price_atoms, filled: order.filled_lots,
                unchanged: (price == order.price_ticks).then_some(total),
            }, None, &amend_quota, amend_cost, f64::INFINITY, decision, work)?;
        }
        if unsigned > 0 {
            decision.omissions.push((format!("amend-{}", order.order_id), format!(
                "{unsigned} prices out of every row's reach are worth at most the old generation in flight alone, whose least advantage over the two sides' joint laws is not positive ({:.3e}; greatest {:.3e}): no quantity of them can be signed",
                floor.unwrap_or(f64::NAN), bound.unwrap_or(f64::NAN))));
        }
    }
    // Two-sided plans: both sides empty, nothing in flight, and room for
    // the second command in every request window (the follower is sent
    // before a window that admits one Post has reset only if it admits
    // two). Per first side, the other side's best single Post follows; the
    // plan without a first command is valued once.
    if resting.is_empty() && protected_sides.is_empty() && inputs.request_headroom >= 2
        && inputs.admitted(CommandOperation::Post).is_none_or(|admitted| admitted >= 2)
    {
        let singles: [u64; 2] = [-1_i8, 1].map(|side| search.results.iter()
            .filter(|result| matches!(result.command, RowCommand::Post { row } if row.side == side))
            .map(|result| result.low.len() as u64).sum::<u64>() + pruned_single.get()[usize::from(side > 0)]);
        search.coverage.pair_quantities_domain = singles[0].saturating_mul(singles[1]);
        for side in [first_side, -first_side] {
            let Some((_, leg)) = best_single[usize::from(-side > 0)] else { continue };
            if best_single[usize::from(side > 0)].is_none() || !search.open { continue; }
            let following = SideLaw::Following(generation(
                ScanOrder { side: leg.side, price: leg.price, queue: leg.queue, age: 0.0 }, leg.lots, Life::Posted));
            scan_posts(side, Some((leg, following)), &mut search, decision, work)?;
        }
    }

    if let Some(h) = held_history.as_mut() {
        h.rows = next_rows.into_inner();
        h.preferred = leading.get().map(|sides| sides.map(|leader| leader.map(|(_, price)| price)));
    }
    drop(held_history);
    // The winner: the plan with the largest advantage over Keep/Wait beyond
    // its ordering error whose first command also adds value beyond its own
    // under its own continuation and is legal to send now. The rows are
    // read where the scan left them; a command the Core refuses is set
    // aside and the next best is tried. Without one the baseline stays
    // (#407 K7): no command is sent for an advantage that is not positive.
    let Search {
        results, mut ranked, mut coverage, unresolved, relaxed, step_error, nearest, uncertified_negative, unvalued, ..
    } = search;
    let signed = ranked.len();
    let mut chosen = None;
    while let Some((advantage, std::cmp::Reverse(index), std::cmp::Reverse(offset))) = ranked.pop() {
        let advantage = f64::from_bits(advantage);
        let result = &results[index];
        let Some((candidate, legal)) = executable(result, offset)? else { continue };
        match legal {
            Ok(desired) => {
                chosen = Some((advantage, index, offset, candidate, desired));
                decision.advantage = Some(AdvantageBound { advantage, error: result.error[offset] });
                break;
            }
            Err(reason) => decision.omissions.push((candidate.label, reason)),
        }
    }
    if coverage.cross_class_skipped > 0 {
        let share = coverage.cross_class_skipped as f64 / coverage.quantities_valued.max(1) as f64;
        decision.omissions.push(("cross-class".into(), format!(
            "{} of {} candidate quantities ({:.1} %) read a value difference across closed classes far from every boundary and were left out",
            coverage.cross_class_skipped, coverage.quantities_valued, share * 100.0)));
    }
    if unresolved > 0 {
        let smallest = scan.steps.iter().copied().fold(f64::INFINITY, f64::min);
        decision.omissions.push(("numerical_unresolved".into(), format!(
            "{unresolved} candidates with a possible positive advantage lack Â − ε > 0 (ε = the reads of V the two plans do not share, each adjacent value difference at its own D: {smallest:.3e} to {step_error:.3e} over the decision's value window; and the share error of the thinned answer laws the plans' states read; nearest Â {}): order nothing",
            nearest.map_or("none".to_string(), |(_, advantage, [value, command])|
                format!("{advantage:.3e} against ε = value {value:.3e} + command {command:.3e}")))));
    }
    if relaxed.0 > 0 {
        decision.omissions.push(("advantage_relaxation".into(), format!(
            "{} candidate quantities replace an order of a baseline that is a range over the two sides' joint law: compared by min J_a − max J_0, a rectangular relaxation of inf_θ [J_a(θ) − J_0(θ)] with slack at most {:.3e}",
            relaxed.0, relaxed.1)));
    }
    // The state labels (R3 §11).
    let search_incomplete = coverage.budget_ended || coverage.depth_incomplete || coverage.prices_uncovered > 0 || coverage.prices_support_capped > 0
        || coverage.pair_quantities_valued.saturating_add(coverage.pair_quantities_pruned) < coverage.pair_quantities_domain;
    // A row left out for want of a law, or a difference across closed
    // classes, is the model's; one whose arithmetic failed is a sign the
    // computation did not fix; one a published table does not reach is
    // counted with the uncovered rows above.
    let model_unidentified = unvalued[0] > 0 || coverage.cross_class_skipped > 0;
    let unresolved = unresolved + unvalued[1] as usize;
    // The statistical part of the command-law errors is the prediction
    // error of the identified model: it is in no ε, and a winner chosen
    // beside it has no proven ranking. Its effect on each advantage is not
    // computed, so no ranking is called proven while any read met one.
    let statistical = scan.statistical.get();
    let ranking_unproven = chosen.as_ref().is_some_and(|&(advantage, index, offset, ..)| {
        let floor = advantage - results[index].error[offset];
        search_incomplete || pruned_upper.get() >= floor || statistical > 0.0 || results.iter().enumerate().any(|(at, result)| (0..result.high.len())
            .any(|other| (at, other) != (index, offset) && result.high[other] + result.error[other] >= floor))
    });
    if statistical > 0.0 {
        decision.omissions.push(("statistical_error".into(), format!(
            "a share of a command state read at this cut is off by up to {statistical:.3e} for the resolution of the answer laws' evidence (a statistical error of the identified model, in no ε): the ranking of a winner is not proven")));
    }
    // A winner signed against an empirical error estimate is positive by
    // that estimate, not by a strict certificate (R3 §9, §11): it is
    // recorded with its Â and ε, is not `positive_economic_advantage`, and
    // no command is sent on it; its sign stays `numerical_unresolved`. A
    // candidate below −ε by the same estimate is no proven negative either.
    let facts = StatusFacts {
        chosen: chosen.is_some(), certified: scan.certified, ranking_unproven, search_incomplete, model_unidentified,
        unresolved, uncertified_negative,
    };
    if let Some((advantage, index, offset, candidate, _)) = chosen.take_if(|_| !scan.certified) {
        decision.omissions.push(("empirically_positive".into(), format!(
            "{} leads {signed} candidates with Â {advantage:.3e} beyond ε {:.3e}, an empirical error estimate of the published values with no strict certificate: no command is sent on it",
            candidate.label, results[index].error[offset])));
        decision.advantage = None;
    }
    if uncertified_negative > 0 {
        decision.omissions.push(("empirically_negative".into(), format!(
            "{uncertified_negative} candidates lie below −ε by an empirical error estimate with no strict certificate: not a proven absence of a positive advantage")));
    }
    let status = live_status(&facts);
    decision.live_status = Some(status);
    if let Some(bound) = &decision.advantage {
        eprintln!("live winner: {} Â {:.3e}, ε {:.3e}, {status:?}",
            chosen.as_ref().map_or("", |chosen| chosen.3.label.as_str()), bound.advantage, bound.error);
    }
    let omitted = decision.omissions.len();
    coverage.elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    decision.evaluated_count = Some(usize::try_from(coverage.quantities_valued.saturating_add(coverage.pair_quantities_valued))
        .unwrap_or(usize::MAX));
    decision.live_scan = Some(coverage);

    // The surface of the same scan: Theo, the inventory marginals and
    // curvature of V at the cut, and the geometry of the desired quotes.
    let mid_ticks = (inputs.touch.bid_ticks as f64 + inputs.touch.ask_ticks as f64) / 2.0;
    let theo_ticks = scan.reference_ticks;
    let value_at = |lots: i64| window.contains(&lots).then(|| scan.value(lots, remaining).ok()).flatten();
    let here = value_at(lots);
    let marginal = [-1_i64, 1].map(|step| lots.checked_add(step).and_then(value_at).zip(here).map(|(next, here)| next - here));
    let quote = |side: i8, price: i64, quantity: i64| SurfaceQuote {
        side, price_ticks: price, lots: quantity,
        edge_to_theo_ticks: f64::from(side) * (theo_ticks - price as f64),
        behind_touch_ticks: if side > 0 { inputs.touch.bid_ticks - price } else { price - inputs.touch.ask_ticks },
    };
    let desired_quotes = |state: &DesiredState| [1_i8, -1].map(|side| state.orders.iter().find(|order| order.side == side)
        .map(|order| quote(side, order.price_ticks, order.remaining_lots)));
    let surface = |state: &DesiredState, follower: Option<Leg>, own_increment: Option<f64>| {
        let quotes = desired_quotes(state);
        let both = quotes[0].zip(quotes[1]);
        LiveSurface {
            mid_ticks, theo_ticks,
            expected_change_ticks: scan.rows.iter().map(|row| row.probability * row.price_change_ticks).sum(),
            inventory_marginal: marginal,
            curvature: marginal[0].zip(marginal[1]).map(|(down, up)| -(down + up)),
            quotes,
            spread_ticks: both.map(|(bid, ask)| ask.price_ticks - bid.price_ticks),
            skew_ticks: both.map(|(bid, ask)| (bid.price_ticks as f64 + ask.price_ticks as f64) / 2.0 - theo_ticks),
            follower: follower.map(|leg| quote(leg.side, leg.price, leg.lots)),
            own_increment,
        }
    };
    static LAST_LOG_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let log_due = inputs.now_ns.saturating_sub(LAST_LOG_NS.load(std::sync::atomic::Ordering::Relaxed)) >= 10_000_000_000;
    if log_due || chosen.is_some() {
        LAST_LOG_NS.store(inputs.now_ns, std::sync::atomic::Ordering::Relaxed);
        eprintln!("live scoring: {} Q {keep_q:.6}, chosen advantage {:?}, {} prices valued, {} bounded, {} uncovered, {} unknown, {} quantities, {} of {} pair quantities, {} in flight, {signed} signed, {unresolved} within error, {omitted} omitted, review {review_ms:.2} ms, total {:.2} ms",
            decision.evaluated[0].candidate.label, chosen.as_ref().map(|chosen| chosen.0), coverage.prices_valued,
            coverage.prices_bounded, coverage.prices_uncovered, coverage.prices_unknown, coverage.quantities_valued,
            coverage.pair_quantities_valued, coverage.pair_quantities_domain, coverage.orders_in_flight,
            coverage.elapsed_ns as f64 / 1e6);
    }
    let Some((advantage, index, offset, candidate, desired)) = chosen else {
        decision.live_surface = Some(surface(working, None, None));
        return Ok(());
    };
    // The winner keeps the prediction its own scan computed.
    let result = &results[index];
    decision.live_surface = Some(surface(&desired, result.follower, Some(result.increment[offset])));
    // An advantage range from joint command states left open, without any
    // outcome support: recorded as such.
    if result.joint_open {
        let support = decision.outcome_support.get_or_insert(OutcomeSupport {
            post_rejection: None, post_rejection_bound: None,
            inventory: None, valuations: width as u32, joint_states_open: false,
        });
        support.joint_states_open = true;
    }
    // The winner's label (#409 M4): its target side as valued, with the
    // resting order on the other side of the step.
    let quantity = result.lowest + offset as i64;
    let fill_forecast = result.forecast(offset)?;
    let forecast_label = if coverage.budget_ended {
        decision.omissions.push(("forecast-label".into(), "the decision budget ended before optional calibration labelling".into()));
        None
    } else if fill_forecast.probability.lower != fill_forecast.probability.upper
        || fill_forecast.lots.lower != fill_forecast.lots.upper
        || fill_forecast.lots_squared.lower != fill_forecast.lots_squared.upper
    {
        decision.omissions.push(("forecast-label".into(), "the chosen command has a fill support without a point forecast".into()));
        None
    } else {
        let order_id = match result.command {
            RowCommand::Cancel { order_id } | RowCommand::Amend { order_id, .. } => Some(order_id),
            RowCommand::Post { .. } => None,
        };
        result.target.variable().and_then(|generation| {
            let other = other_order(order_id.unwrap_or(0), generation.order.side);
            scan.forecast_label(order_id, &result.target, quantity, other, work).unwrap_or_else(|reason| {
                decision.omissions.push(("forecast-label".into(), reason.reason));
                None
            })
        })
    };
    decision.economic_qualification = EconomicQualification::PositiveEstimatedAdvantage;
    decision.choice = Choice::Candidate(decision.evaluated.len());
    decision.evaluated.push(Evaluated {
        candidate,
        score: Interval::new(result.least[offset].min(advantage), result.high[offset].max(advantage))?,
        elapsed_seconds: Interval::point(expected_seconds),
        rows: scan.rows.len(),
        command_fill_forecast: Some(fill_forecast),
        forecast_label,
    });
    decision.desired_state = Some(desired);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Baseline, Cause, Caused, Fold, QuotaTable, JointTable, Marginals, RemainderLot, Shifted, StatusFacts, action_error, couplings, exceeds_error,
        live_status, reach_ends, relative_cells, relaxed_row_bounds, row_ranges, solver_resource_exhausted,
    };
    use super::super::fill::conditional_share_parts;

    /// R3 §4/K2: a share of the conditional law (F(t) − F(a))/S(a) read
    /// from an estimate within D of the truth is within 2D/s_min, s_min =
    /// Ŝ(a) − D, for every clock the estimate allows. The bound for two
    /// successive perturbations follows by the triangle inequality.
    #[test]
    fn a_conditional_share_stays_within_its_error() {
        for (answered, thinning, resolution) in [
            (0.0, 0.01, 0.0), (0.3, 0.015625, 0.0), (0.3, 0.0, 0.015625), (0.3, 0.01, 0.005625), (0.9, 0.01, 0.005625),
            (0.98, 0.015625, 0.0), (0.5, 0.0, 0.0),
        ] {
            let d = thinning + resolution;
            let survival = 1.0 - answered;
            let parts = conditional_share_parts(survival, thinning, resolution);
            assert!(parts.iter().all(|part| (0.0..=1.0).contains(part)));
            assert_eq!(parts[0], conditional_share_parts(survival, thinning, 0.0)[0]);
            if survival - d <= 0.0 {
                assert_eq!(parts[1], f64::from(u8::from(resolution > 0.0)));
                continue;
            }
            // A law without one source of error has none of its part.
            assert_eq!(parts[0] == 0.0, thinning == 0.0);
            assert_eq!(parts[1] == 0.0, resolution == 0.0);
            let bound = (parts[0] + parts[1]).min(1.0);
            // Every true (F(a), F(t)) within d of the estimate, monotone.
            for step in 0..=20 {
                let later = answered + (1.0 - answered) * step as f64 / 20.0;
                let estimate = (later - answered) / (1.0 - answered);
                for before in [-d, 0.0, d] {
                    for after in [-d, 0.0, d] {
                        let (true_before, true_later) = (answered + before, later + after);
                        if !(0.0 <= true_before && true_before <= true_later && true_later <= 1.0) { continue; }
                        let truth = (true_later - true_before) / (1.0 - true_before);
                        assert!((truth - estimate).abs() <= bound + 1e-12, "{answered} {d} {later}: {truth} {estimate} {bound}");
                    }
                }
            }
        }
        assert_eq!(conditional_share_parts(0.01, 0.02, 0.0), [1.0, 0.0]);
        assert_eq!(conditional_share_parts(0.01, 0.0, 0.02), [0.0, 1.0]);
        assert_eq!(conditional_share_parts(0.8, f64::NAN, 0.0), [1.0, 0.0]);
        assert_eq!(conditional_share_parts(0.8, 0.0, f64::NAN), [0.0, 1.0]);
    }

    /// The quota table against the closed form of its equation for one
    /// remaining request and two advantages A₁ < A₂ (shares s₁, s₂):
    /// W′ = λ [s₁ (A₁ − W)⁺ + s₂ (A₂ − W)⁺], W(0) = 0, which is
    /// M (1 − e^{−λ(s₁+s₂)τ}) with M = (s₁A₁ + s₂A₂)/(s₁ + s₂) until W
    /// reaches A₁ at τ₁ and A₂ − (A₂ − A₁) e^{−λ s₂ (τ − τ₁)} after it. The
    /// cost of that request, W(1, τ), encloses it on both branches, with
    /// the atoms given in either order.
    #[test]
    fn the_quota_table_follows_its_equation() {
        let (lambda, a, s) = (0.8_f64, [1.0e-4_f64, 3.0e-4], [0.6_f64, 0.3]);
        let mass = s[0] + s[1];
        let mean = (s[0] * a[0] + s[1] * a[1]) / mass;
        let crossing = -(1.0 - a[0] / mean).ln() / (lambda * mass);
        let exact = |tau: f64| if tau <= crossing {
            mean * (1.0 - (-lambda * mass * tau).exp())
        } else {
            a[1] - (a[1] - a[0]) * (-lambda * s[1] * (tau - crossing)).exp()
        };
        let mut work = usize::MAX;
        for tau in [0.5 * crossing, crossing, 3.0 * crossing, 12.0] {
            for atoms in [vec![(s[0], a[0]), (s[1], a[1])], vec![(s[1], a[1]), (s[0], a[0])]] {
                let table = QuotaTable::solve(&(lambda, atoms), 1, tau, &mut work).unwrap();
                let [lower, upper] = table.cost(1, 1, &mut work).unwrap();
                let slack = 1e-7 * a[1];
                assert!(lower - slack <= exact(tau) && exact(tau) <= upper + slack, "{tau}: {lower} {} {upper}", exact(tau));
                assert!(upper - lower <= 1e-4 * a[1]);
            }
        }
    }

    #[test]
    fn small_quota_tails_enclose_the_positive_marginal() {
        // With identical unit rewards, the j-th request is used exactly
        // when at least j opportunities arrive. Sum those Poisson tails.
        let mut work = usize::MAX;
        let table = QuotaTable::solve(&(1.0, vec![(1.0, 1.0)]), 100, 1.0, &mut work).unwrap();
        let tail = |j| {
            let mut mass = (-1.0_f64).exp();
            let mut total = 0.0;
            for i in 1..=100 {
                mass /= i as f64;
                if i >= j { total += mass; }
            }
            total
        };
        for (n, k) in [(20, 1), (21, 2), (60, 1), (100, 2)] {
            let exact: f64 = (n-k+1..=n).map(tail).sum();
            let [lo, hi] = table.cost(n, k, &mut work).unwrap();
            assert!(0.0 < exact && lo <= exact && exact <= hi && hi <= f64::EPSILON);
        }
        // Both the mean and the final monetary bound can underflow in
        // binary64 even though the exact marginal is strictly positive.
        let tiny = f64::from_bits(1);
        let law = (tiny, vec![(1.0, tiny)]);
        let table = QuotaTable::solve(&law, 2, 0.5, &mut work).unwrap();
        assert_eq!(table.cost(2, 1, &mut work).unwrap(), [0.0, tiny]);
        let reset = QuotaTable::solve(&law, 2, 0.0, &mut work).unwrap();
        assert_eq!(reset.cost(2, 1, &mut work).unwrap(), [0.0, 0.0]);
    }

    /// A failure keeps the cause stated where it arose (R3 §11): a charge
    /// the budget refused is the budget's and any other failure of it the
    /// arithmetic's, a law computed on the budget is the budget's or the
    /// law's, and the reason reaches a caller that only reports it.
    #[test]
    fn a_failure_keeps_its_cause() {
        let exhausted = "inventory solver budget exhausted";
        assert!(solver_resource_exhausted(exhausted));
        let failed = |reason: &str| -> crate::Result<()> { Err(reason.into()) };
        assert_eq!(failed(exhausted).spent().unwrap_err().cause, Cause::Budget);
        assert_eq!(failed("quantity overflow").spent().unwrap_err().cause, Cause::Numerical);
        assert_eq!(failed(exhausted).lawful().unwrap_err().cause, Cause::Budget);
        assert_eq!(failed("Unknown: no answer law").lawful().unwrap_err().cause, Cause::Model);
        assert_eq!(failed("x").model().unwrap_err().cause, Cause::Model);
        assert_eq!(failed("x").coverage().unwrap_err().cause, Cause::Coverage);
        assert_eq!(failed("x").numerical().unwrap_err().cause, Cause::Numerical);
        let reported: crate::Result<()> = (|| Ok(failed("past the held table").coverage()?))();
        assert_eq!(reported.unwrap_err(), "past the held table");
    }

    /// R3 §11: the six labels each on its own condition. A winner beyond
    /// an empirical ε is not a positive economic advantage and orders
    /// nothing; neither sign of an uncertified ε is reported as no edge; a
    /// certified winner stands beside an unproven ranking and an incomplete
    /// search.
    #[test]
    fn the_live_labels_follow_the_certificate() {
        let facts = |chosen: bool, certified: bool| StatusFacts {
            chosen, certified, ranking_unproven: false, search_incomplete: false, model_unidentified: false,
            unresolved: 0, uncertified_negative: 0,
        };
        let empirical = live_status(&facts(true, false));
        assert!(!empirical.positive_economic_advantage && empirical.numerical_unresolved && !empirical.no_positive_edge);
        let certified = live_status(&StatusFacts { ranking_unproven: true, search_incomplete: true, ..facts(true, true) });
        assert!(certified.positive_economic_advantage && certified.ranking_unproven && certified.search_incomplete);
        assert!(!certified.numerical_unresolved && !certified.no_positive_edge);
        let negative = live_status(&StatusFacts { uncertified_negative: 3, ..facts(false, false) });
        assert!(negative.numerical_unresolved && !negative.no_positive_edge && !negative.positive_economic_advantage);
        let none = live_status(&facts(false, true));
        assert!(none.no_positive_edge && !none.numerical_unresolved);
        assert!(!live_status(&facts(false, false)).no_positive_edge);
        for blocked in [
            StatusFacts { unresolved: 1, ..facts(false, true) },
            StatusFacts { search_incomplete: true, ..facts(false, true) },
            StatusFacts { model_unidentified: true, ..facts(false, true) },
        ] {
            let status = live_status(&blocked);
            assert!(!status.no_positive_edge && !status.positive_economic_advantage);
            assert_eq!(status.numerical_unresolved, blocked.unresolved > 0);
            assert_eq!(status.model_unidentified, blocked.model_unidentified);
        }
    }

    fn law(fills: &[f64]) -> std::rc::Rc<Vec<RemainderLot>> {
        std::rc::Rc::new(fills.iter().map(|&fill| RemainderLot { fill, ..RemainderLot::default() }).collect())
    }

    /// "最小数学关闭证据" (#407 C): a bid and an ask of one lot each, each
    /// filled later with probability 1/2, from q = 0 under V(n) = −n². The
    /// value E[V(F_b − F_a)] = −E[(F_b − F_a)²] is −1, −1/2 and 0 under the
    /// antitone, independent and comonotone couplings. Its marginal terms
    /// are −1/2 − 1/2 and its two-sided term P(both) κ with κ = 2: the
    /// range is exactly [−1, 0], and the product of the marginals (−1/2) is
    /// one point inside it, not the value.
    #[test]
    fn two_sided_rows_span_every_coupling_of_bernoulli_fills() {
        let value = |n: i64| -(n * n) as f64;
        let kappa = |n: i64| 2.0 * value(n) - value(n - 1) - value(n + 1);
        let marginal = 0.5 * (value(1) - value(0)) + 0.5 * (value(-1) - value(0));
        let mut work = usize::MAX;
        let table = JointTable::build(&law(&[0.5]), 1, 1, |_, _| Ok((kappa(0), 2.0)), &mut work).unwrap();
        let [low, high, error] = table.bounds(1, 0.5).unwrap();
        assert_eq!([value(0) + marginal + low, value(0) + marginal + high, error], [-1.0, 0.0, 1.0]);
        let independent = value(0) + marginal + 0.25 * kappa(0);
        assert!(value(0) + marginal + low < independent && independent < value(0) + marginal + high);
    }

    /// Two lots a side, every joint law of K_t, K_o ∈ {0, 1, 2} with their
    /// marginals (the vertices of the transportation polytope): the summed
    /// lot rows are the exact extremes when κ keeps one sign and enclose
    /// them when it does not.
    #[test]
    fn two_sided_rows_are_the_coupling_extremes_under_one_curvature_sign() {
        let (target, other) = ([0.7, 0.25], [0.6, 0.45]);
        let tails = |tails: [f64; 2]| [1.0 - tails[0], tails[0] - tails[1], tails[1]];
        let mut vertices = Vec::new();
        let mut work = usize::MAX;
        couplings(tails(target), tails(other), &mut vertices, &mut work).unwrap();
        for kappas in [[[1.0, 0.5], [2.0, 0.25]], [[-1.0, -0.5], [-2.0, -0.25]], [[1.0, -0.5], [-2.0, 0.25]]] {
            let cost = |x: usize, y: usize| -> f64 { (0..x).flat_map(|i| (0..y).map(move |j| (i, j))).map(|(i, j)| kappas[i][j]).sum() };
            let values: Vec<f64> = vertices.iter().map(|coupling| (0..9).map(|cell| coupling[cell] * cost(cell / 3, cell % 3)).sum()).collect();
            let exact = [values.iter().copied().fold(f64::INFINITY, f64::min), values.iter().copied().fold(f64::NEG_INFINITY, f64::max)];
            let table = JointTable::build(&law(&other), 2, 2, |i, j| Ok((kappas[i - 1][j - 1], 0.0)), &mut work).unwrap();
            let mut bounds = [0.0; 2];
            for (i, &a) in target.iter().enumerate() {
                let [low, high, _] = table.bounds(i + 1, a).unwrap();
                bounds[0] += low;
                bounds[1] += high;
            }
            let one_sign = kappas.iter().flatten().all(|&k| k >= 0.0) || kappas.iter().flatten().all(|&k| k <= 0.0);
            if one_sign {
                assert!((bounds[0] - exact[0]).abs() < 1e-12 && (bounds[1] - exact[1]).abs() < 1e-12, "{bounds:?} {exact:?}");
            } else {
                assert!(bounds[0] <= exact[0] + 1e-12 && exact[1] <= bounds[1] + 1e-12, "{bounds:?} {exact:?}");
                assert!(bounds[0] < exact[0] - 1e-9 || exact[1] < bounds[1] - 1e-9, "{bounds:?} {exact:?}");
            }
        }
    }

    /// The prefix table reads the same sums as taking each lot pair's own
    /// Fréchet end (#409: the table is an equivalent computation): a law
    /// that is not monotone and has lots that never fill, κ of both signs,
    /// every target tail from 0 to 1.
    #[test]
    fn the_joint_table_equals_the_lot_by_lot_frechet_sum() {
        let other = [0.31, 0.0, 0.92, 0.5, 0.5, 0.07, 1.0, 0.0, 0.64];
        let kappa = |i: usize, j: usize| ((i * 7 + j * 13) % 11) as f64 - 4.5;
        let error = |i: usize, j: usize| 0.25 + ((i + 3 * j) % 5) as f64;
        let mut work = usize::MAX;
        let table = JointTable::build(&law(&other), other.len(), 6, |i, j| Ok((kappa(i, j), error(i, j))), &mut work).unwrap();
        for i in 1..=6 {
            for step in 0..=40 {
                let a = step as f64 / 40.0;
                let mut direct = [0.0; 3];
                for (offset, &b) in other.iter().enumerate() {
                    let (low, high) = ((a + b - 1.0).max(0.0), a.min(b));
                    let kappa = kappa(i, offset + 1);
                    direct[0] += if kappa >= 0.0 { low } else { high } * kappa;
                    direct[1] += if kappa >= 0.0 { high } else { low } * kappa;
                    direct[2] += high * error(i, offset + 1);
                }
                let bounds = table.bounds(i, a).unwrap();
                for (bound, direct) in bounds.iter().zip(direct) {
                    assert!((bound - direct).abs() < 1e-12, "lot {i}, a {a}: {bounds:?} {direct}");
                }
            }
        }
    }

    /// "最小数学关闭证据" (#407 C), the same θ: the other side's order is
    /// in the book with an unknown share θ ∈ [0, 1], J_0 = θ without the
    /// target and J_a = θ + 0.02 with it. Ranged under one θ, the
    /// difference is +0.02 at every θ; min J_a − max J_0 is −0.98, a
    /// relaxation whose slack is the baseline's whole width.
    #[test]
    fn a_candidate_and_its_baseline_share_one_theta() {
        let alone = [1.0, 0.0, 0.0];
        let cells = |value: &dyn Fn(usize) -> f64| -> Vec<Vec<f64>> { (0..9).map(|cell| vec![value(cell)]).collect() };
        let with = cells(&|cell| alone[cell % 3] + 0.02);
        let relative = cells(&|cell| alone[cell % 3] + 0.02 - alone[cell % 3]);
        let baseline = cells(&|cell| alone[cell % 3]);
        let exact = cells(&|_| 0.0);
        let present = Marginals::one([(1.0, None), (0.0, None), (0.0, None)]);
        let share = |theta: f64| [(theta, None), (0.0, None), (1.0 - theta, None)];
        let mut other = Marginals::one(share(0.0));
        other.states[1] = share(1.0);
        other.count = 2;
        let (mut vertices, mut work) = (Vec::new(), usize::MAX);
        let mut range = |cells: &Vec<Vec<f64>>| {
            let mut extremes: [Vec<f64>; 3] = std::array::from_fn(|_| vec![0.0]);
            row_ranges(
                [cells, cells, &exact], 1, [true, false, false], [true, false, true], &present, &other, &mut vertices,
                &mut extremes, &mut work,
            ).unwrap();
            [extremes[0][0], extremes[1][0]]
        };
        let (with, relative, baseline) = (range(&with), range(&relative), range(&baseline));
        assert!((relative[0] - 0.02).abs() < 1e-15 && (relative[1] - 0.02).abs() < 1e-15, "{relative:?}");
        assert_eq!(baseline, [0.0, 1.0]);
        let relaxed = with[0] - baseline[1];
        assert!((relaxed + 0.98).abs() < 1e-15, "{relaxed}");
        // The slack of the relaxation is at most the baseline's width.
        assert!(relative[0] - relaxed <= baseline[1] - baseline[0] + 1e-15);
    }

    /// "最小数学关闭证据" (#407 B): a common level B of both plans' values
    /// cancels in the action difference the scan forms (`relative_cells`,
    /// then `row_ranges` under one θ of the other side's state): B + 0.030
    /// against B + 0.010 is +0.020 at B = 0, 49.68 and 10⁶ alike, signed
    /// with ε = 0.005 and unresolved with ε = 0.025; a cell without the
    /// target is the baseline itself.
    #[test]
    fn a_common_level_cancels_in_the_action_difference() {
        let present = Marginals::one([(1.0, None), (0.0, None), (0.0, None)]);
        let share = |theta: f64| [(theta, None), (0.0, None), (1.0 - theta, None)];
        let mut other = Marginals::one(share(0.0));
        other.states[1] = share(1.0);
        other.count = 2;
        let (mut vertices, mut work) = (Vec::new(), usize::MAX);
        for level in [0.0, 49.68, 1e6] {
            let mut low: Vec<Vec<f64>> = vec![vec![level + 0.030]; 9];
            let mut high = low.clone();
            let mut change: Vec<Vec<f64>> = vec![vec![0.004]; 9];
            relative_cells([&mut low, &mut high, &mut change], [level + 0.010; 3], [true, false, false]);
            assert_eq!((low[3][0], high[5][0], change[8][0]), (0.0, 0.0, 0.0));
            let mut extremes: [Vec<f64>; 3] = std::array::from_fn(|_| vec![0.0]);
            row_ranges(
                [&low, &high, &change], 1, [true, false, false], [true, false, true], &present, &other, &mut vertices,
                &mut extremes, &mut work,
            ).unwrap();
            let [least, greatest, value] = [extremes[0][0], extremes[1][0], extremes[2][0]];
            assert!((least - 0.020).abs() < 1e-9 && least == greatest, "{level}: {least} {greatest}");
            assert_eq!(value, 0.004);
            let error = |value: f64| action_error(value, 0.5, 0.001).iter().sum::<f64>();
            assert!(exceeds_error(least, error(value)), "{level}");
            assert!(!exceeds_error(least, error(value + 0.020)), "{level}");
        }
        // 2d × spread, and never more than the whole spread.
        assert_eq!(action_error(0.004, 0.5, 0.01), [0.004, 0.01]);
        assert_eq!(action_error(0.0, 0.5, 0.75), [0.0, 0.5]);
        assert!(!exceeds_error(f64::INFINITY, 0.0) && !exceeds_error(1.0, f64::NAN));
    }

    /// #409: the fold reads Σ_k P(F = k) V(n + s k, t) from the mixtures of
    /// the two node rows of t's segment, the same as summing V over the
    /// fills: either side's step, the last mass taking the whole tail at the
    /// order's quantity, a row that fills nothing, an order of no lots, and
    /// a fill that is certain (no mass at k = 0).
    #[test]
    fn a_fold_equals_the_sum_over_the_fills() {
        let node = |node: usize, lots: i64, left_limit: bool| {
            (lots * lots) as f64 * 0.01 + (node as f64 + 1.0) * 0.3 * lots as f64 - if left_limit { 0.07 * lots as f64 } else { 0.0 }
        };
        let value = |lots: i64, share: f64| {
            let left = node(0, lots, false);
            if share == 0.0 { left } else { left + share * (node(1, lots, true) - left) }
        };
        let mut work = usize::MAX;
        let cases: [(&[f64], i64, usize); 6] = [
            (&[1.0, 0.6, 0.25, 0.1, 0.03], 1, 3), (&[1.0, 0.6, 0.25, 0.1, 0.03], -1, 3), (&[1.0, 0.6, 0.25, 0.1, 0.03], -1, 4),
            (&[1.0, 0.0, 0.0], 1, 2), (&[1.0], -1, 0), (&[1.0, 1.0, 0.4], 1, 2),
        ];
        for (tails, side, lots) in cases {
            let fold = Fold::of(|k| tails[k], side, lots as i64, &mut work).unwrap();
            let mass = |k: usize| if k < lots { tails[k] - tails[k + 1] } else { tails[k] };
            assert!((fold.total - 1.0).abs() < 1e-15, "{tails:?}");
            assert_eq!(fold.masses.len(), (0..=lots).filter(|&k| mass(k) > 0.0).count());
            for inventory in [-3_i64, 0, 5] {
                for share in [0.0, 0.37] {
                    let direct: f64 = (0..=lots).map(|k| mass(k) * value(inventory + side * k as i64, share)).sum();
                    let left = fold.mix(inventory, |lots| Ok::<_, String>(node(0, lots, false))).unwrap();
                    let folded = if share == 0.0 {
                        left
                    } else {
                        left + share * (fold.mix(inventory, |lots| Ok::<_, String>(node(1, lots, true))).unwrap() - left)
                    };
                    assert!((folded - direct).abs() < 1e-12, "{tails:?} {side} {lots} {inventory} {share}: {folded} {direct}");
                }
            }
            // A read outside the window is Unknown for the whole fold.
            let outside = fold.masses[fold.masses.len() - 1].0;
            assert!(fold.mix(0, |lots| if lots == outside { Err(String::from("Unknown")) } else { Ok(0.0) }).is_err());
        }
    }

    /// #407 B: against the same order's reads without the target, only the
    /// mass that the target's immediate fills leave at the cut's inventory
    /// cancels (the same differences, the same weight); every moved mass
    /// counts at both inventories, even where their error bounds are equal.
    #[test]
    fn only_the_unmoved_mass_of_the_other_sides_reads_cancels() {
        let tails = [1.0, 0.5, 0.2, 0.05];
        for errors in [[0.3, 0.7, 0.1, 0.9], [0.4, 0.4, 0.4, 0.4]] {
            for lots in 1..=3_usize {
                let mut shifted = Shifted::new(errors[0], tails[1]);
                for k in 1..=lots {
                    shifted.fill(tails[k], errors[k]);
                }
                let mass = |k: usize| if k < lots { tails[k] - tails[k + 1] } else { tails[k] };
                let reads: f64 = (0..=lots).map(|k| mass(k) * errors[k]).sum();
                let moved: f64 = (1..=lots).map(|k| mass(k) * (errors[k] + errors[0])).sum();
                assert!((shifted.reads() - reads).abs() < 1e-15, "{lots}: {} {reads}", shifted.reads());
                assert!((shifted.moved() - moved).abs() < 1e-15, "{lots}: {} {moved}", shifted.moved());
                // Never less than the moved mass's reads at the cut alone.
                assert!(shifted.moved() >= tails[1] * errors[0] - 1e-15);
            }
        }
        // No immediate fill: everything is common and cancels.
        let unmoved = Shifted::new(0.3, 0.0);
        assert_eq!((unmoved.reads(), unmoved.moved()), (0.3, 0.0));
    }

    /// #409: a candidate worth at most a plan at every inventory and under
    /// every joint law, with a quota no less than the least, has its least
    /// advantage over the support at most the plan's floor and, at the
    /// inventory where it is smallest, its greatest at most the bound: a
    /// floor that is not positive leaves nothing of the row to sign.
    #[test]
    fn an_out_of_reach_amendment_is_bounded_by_its_old_generation_alone() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let range = |low: f64, width: f64| Baseline { value: [low, low + width], reads: 0.0, spread: 0.0 };
        for _ in 0..500 {
            let corners = 1 + (next() * 3.0) as usize;
            let keep: Vec<Baseline> = (0..corners).map(|_| range(next() - 0.5, next() * 0.3)).collect();
            let plan: Vec<Baseline> = (0..corners).map(|_| range(next() - 0.5, next() * 0.3)).collect();
            let quotas: Vec<[f64; 2]> = (0..corners).map(|_| { let low = next() * 0.1; [low, low + next() * 0.1] }).collect();
            let least_quota = quotas.iter().map(|quota| quota[0]).fold(f64::INFINITY, f64::min);
            let [bound, floor] = reach_ends(&plan, &keep, least_quota);
            assert!(floor <= bound);
            // The candidate: below the plan at each end, by any amount.
            let candidate: Vec<[f64; 2]> = plan.iter().map(|plan| { let low = plan.value[0] - next() * 0.2; [low, (plan.value[1] - next() * 0.2).max(low)] }).collect();
            let least = (0..corners).map(|c| candidate[c][0] - keep[c].value[1] - quotas[c][1]).fold(f64::INFINITY, f64::min);
            let greatest = (0..corners).map(|c| candidate[c][1] - keep[c].value[0] - quotas[c][0]).fold(f64::INFINITY, f64::min);
            assert!(least <= floor + 1e-15, "{least} > {floor}");
            assert!(greatest <= bound + 1e-15, "{greatest} > {bound}");
        }
    }

    /// Final design §17 "冷启动拒单与相关性": a two-sided plan whose
    /// exact value over the couplings, as a function of the acceptance
    /// 1 − ρ shared by both Posts, is positive at both ends of the rejection
    /// support and negative inside it. The row's bound is not positive, so
    /// the plan cannot be selected; and it lies below the exact minimum at
    /// every acceptance of the support.
    #[test]
    fn a_two_sided_plan_negative_inside_the_rejection_support_is_not_positive() {
        // States 0 (live) and 2 (rejected); B_00 − B_02 − B_20 + B_22 = 1.
        let mut branches = [0.0_f64; 9];
        branches[0] = 0.8;
        branches[2] = -0.05;
        branches[6] = -0.05;
        branches[8] = 0.1;
        let (low, high) = (0.3_f64, 0.7_f64);
        let marginal = |accepted: f64| [accepted, 0.0, 1.0 - accepted];
        let mut vertices = Vec::new();
        let mut work = usize::MAX;
        let mut exact = |accepted: f64| -> f64 {
            couplings(marginal(accepted), marginal(accepted), &mut vertices, &mut work).unwrap();
            vertices.iter().map(|coupling| (0..9).map(|cell| coupling[cell] * branches[cell]).sum::<f64>())
                .fold(f64::INFINITY, f64::min)
        };
        assert!(exact(low) > 0.0 && exact(high) > 0.0, "{} {}", exact(low), exact(high));
        let inside = (0..=400).map(|step| exact(low + (high - low) * step as f64 / 400.0)).fold(f64::INFINITY, f64::min);
        assert!(inside < 0.0, "{inside}");
        let state = |accepted: f64| [(accepted, None), (0.0, None), (1.0 - accepted, None)];
        let mut ends = Marginals::one(state(low));
        ends.states[1] = state(high);
        ends.count = 2;
        let present = [true, false, true];
        let cells: Vec<Vec<f64>> = branches.iter().map(|&value| vec![value]).collect();
        let exact: Vec<Vec<f64>> = vec![vec![0.0]; 9];
        let mut extremes: [Vec<f64>; 3] = std::array::from_fn(|_| vec![0.0]);
        relaxed_row_bounds([&cells, &cells, &exact], 1, present, present, &ends, &ends, &mut extremes, &mut work).unwrap();
        let bound = extremes[0][0];
        assert!(bound <= inside + 1e-12, "{bound} > {inside}");
        assert!(bound <= 0.0, "{bound}");
    }
}
