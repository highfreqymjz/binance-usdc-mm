use super::interval::Interval;
use super::inventory::SolverWork;
use super::select::{Candidate, CandidateKind, ControlInputs, JointLeg};
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};
/// One valued plan.
#[derive(Clone, Debug)]
pub(crate) struct Valued {
    pub candidate: Candidate,
    /// One outward-rounded interval, shared by admission, ranking and recording.
    pub score: Interval,
}
/// What became of one side's passive prices in the enumeration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SideCoverage {
    /// Passive prices with a law in the legal domain.
    pub prices: u32,
    /// Prices with no legal size (venue minimum, mandate capacity or
    /// inventory room).
    pub no_legal_quantity: u32,
    /// Prices with at least one fully valued proposal.
    pub valued: u32,
    /// Prices with no supported size proposal.
    pub uncovered: u32,
}

/// Coverage of the direct enumeration (§6.1 "evaluated/eligible/uncovered
/// counts"). Plan counts saturate at u64::MAX.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Coverage {
    pub reference_lots: i64,
    pub matched_rows: usize,
    pub no_service: u64,
    pub mandate_refused: u64,
    pub unsafe_pair: u64,
    pub nonpositive_gain: u64,
    pub uncertain_gain: u64,
    // Signed utility differences in trillionths, never used for selection.
    pub best_rejected_pico: Option<[i64; 2]>,
    /// Plans of the covered legal domain: Keep, one-sided, non-crossing pairs.
    pub plans: u64,
    /// Plans the enumeration reached (valued or omitted with a reason).
    pub visited: u64,
    pub valued: u64,
    /// Two-sided plans of the domain, and of them valued.
    pub pairs: u64,
    pub pairs_valued: u64,
    /// Plans the quote gate, request quota, mandate or reachable lattice
    /// refused; of them, those the request windows refused at the cut.
    pub refused: u64,
    pub quota_refused: u64,
    /// Bid (0) and ask (1), as every side index of the decision.
    pub sides: [SideCoverage; 2],
}
#[derive(Clone, Debug, Default)]
pub(crate) struct Selection {
    /// The baseline first.
    pub valued: Vec<Valued>,
    pub omitted: Vec<(Candidate, String)>,
    /// Index of the first certified positive plan, or None to keep the baseline.
    pub choice: Option<usize>,
    pub diagnostics: Option<super::select::QuoteDiagnostics>,
    /// The resource that ended the enumeration before every plan was
    /// visited: the plans valued before it keep their B.
    pub stopped_positive: bool,
    pub coverage: Coverage,
    /// Aggregates over every plan valued or omitted, retained or not
    /// (a streaming selection keeps only the baseline and the current
    /// best in `valued` and the first omission of each kind in `omitted`).
    pub valued_count: usize,
    pub omitted_count: usize,
    /// The largest A + ε of a valued plan other than the baseline and the
    /// choice: the winner's ranking is unproven when it reaches B*.
    pub runner_up_upper: f64,
    /// Some plan with A + ε > 0 ≥ B (numerically unresolved), and per side
    /// such a plan posting on it (ask, bid in reporting order).
    pub numerical_unresolved: bool,
    pub numerical_unresolved_posts: [bool; 2],
    pub model_unidentified: bool,
}
// Request windows are immutable during selection. Cache only the capacity
// of each operation, never a reservation or an authorization to dispatch.
fn quota_admits(
    cut: &ControlInputs<'_>,
    plan: &Plan,
    capacity: &mut [Option<u64>; 3],
) -> Result<bool> {
    use super::model::CommandOperation;
    let mut counts = [0u64; 3];
    for command in &plan.commands {
        let (i, operation) = match &command.action {
            Action::Post { .. } => (0, CommandOperation::Post),
            Action::Cancel { .. } => (1, CommandOperation::Cancel),
            Action::Amend { .. } => (2, CommandOperation::Amend),
            Action::Reduce { .. } => return Ok(false),
        };
        let limit = match capacity[i] {
            Some(n) => n,
            None => {
                let n = cut.admitted(operation)?;
                capacity[i] = Some(n);
                n
            }
        };
        counts[i] += 1;
        if counts[i] > limit {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether the mandate permits a plan's commands: the Amend and Cancel
/// permissions (no economic Reduce). Sizes and capacities are the
/// enumeration's (`cut_domain`); the engine's quote gate checks the rest
/// through `legal`.
fn mandate_permits(cut: &ControlInputs<'_>, plan: &Plan) -> bool {
    plan.commands.iter().all(|command| match &command.action {
        Action::Post { .. } => true,
        Action::Amend { .. } => cut.amend_allowed,
        Action::Cancel { .. } => cut.cancel_allowed,
        Action::Reduce { .. } => false,
    })
}

pub(crate) const POSITIVE_END: &str = "Anytime: positive lower bound, global ranking incomplete";
/// Use the same outward endpoints for scheduling, selection and the WAL.
pub(super) fn score_interval(center: f64, radius: f64) -> Result<Interval> {
    Interval::point(center).add(Interval::new(-radius, radius)?)
}

use super::{
    model::Model,
    reward::MakerFee,
    select::{
        Decision, FillForecastMoments, FillForecastOutcome, JointFillForecast, OrderFillForecast,
    },
    surface::{Action as Move, BookCut, Economics, GRID, KeepValue, Leg, Query, Score, Surface},
};
pub(crate) fn timing(model: &Model) -> Result<(u64, u64, u64)> {
    // Round observed latency and memory half-life to dyadic ns buckets to
    // allow neighboring calibrations to share the same frozen time boundary.
    let law = model
        .execution
        .confirmation_latency
        .as_ref()
        .ok_or("Unknown: no latency observations")?;
    let lag = law
        .answered
        .iter()
        .filter_map(|points| {
            let total = points.last()?.point;
            points
                .iter()
                .find(|p| p.point >= total * 0.5)
                .map(|p| p.seconds)
        })
        .reduce(f64::max)
        .ok_or("Unknown: no command times")?;
    let (beta, slow) = model
        .market
        .parameters
        .beta
        .iter()
        .map(|&v| (v, v))
        .reduce(|(fast, slow), (v, _)| (fast.max(v), slow.min(v)))
        .ok_or("Unknown: no memory rate")?;
    let bucket = |seconds: f64| {
        ((seconds * 1e9).ceil() as u64)
            .checked_next_power_of_two()
            .ok_or("time bucket overflow")
    };
    let l = bucket(lag)?;
    let h = bucket((std::f64::consts::LN_2 / beta).max(2. * lag))?;
    let release = bucket((std::f64::consts::LN_2 / slow).max(2. * lag))?;
    if h <= l || h.checked_add(release).is_none() {
        return Err("Unknown: latency support".into());
    }
    Ok((h, l, release))
}
fn pressure(m: &Model, memory: &[Vec<f64>], features: &[f64]) -> Result<(f64, [f64; 12])> {
    use crate::joint::hawkes::EventKind::*;
    let params = &m.market.parameters;
    let rates = super::condition::intensities(params, memory, features)?;
    let mut imbalance = 0.;
    let mut flow = 0.;
    let mut channels = [0.; 12];
    for (channel, r) in params.channels.iter().zip(rates) {
        let index = match channel.kind {
            ConsumeBid => 0,
            ConsumeAsk => 1,
            AddBid => 2,
            AddAsk => 3,
            RemoveBid => 4,
            RemoveAsk => 5,
            ReferenceUp => 6,
            ReferenceDown => 7,
            MarkUp => 8,
            MarkDown => 9,
        };
        channels[index] += r;
        if index < 2 {
            channels[10 + index] += r * channel.mark_scale
        }
        let direction = match channel.kind {
            ConsumeBid | RemoveBid | AddAsk | ReferenceDown | MarkDown => -1.,
            ConsumeAsk | RemoveAsk | AddBid | ReferenceUp | MarkUp => 1.,
        };
        let amount = r * channel.mark_scale;
        imbalance += direction * amount;
        flow += amount;
    }
    let value = imbalance / flow.max(f64::EPSILON);
    if !value.is_finite() {
        return Err("Unknown: nonfinite channel pressure".into());
    }
    if channels.iter().any(|v| !v.is_finite() || *v < 0.) {
        return Err("Unknown: channel rate".into());
    }
    Ok((value, channels.map(f64::ln_1p)))
}
pub(crate) fn observation(
    book: &crate::facts::Book,
    at: u64,
    m: &Model,
    memory: &[Vec<f64>],
    features: &[f64],
    own: &std::collections::BTreeMap<(i64, i64), i128>,
) -> Result<BookCut> {
    let (pressure, channels) = pressure(m, memory, features)?;
    let mut b = BookCut {
        at,
        pressure,
        channels,
        ..Default::default()
    };
    for s in 0..2 {
        let mut index = 0;
        let mut add = |(&price, &size): (&i64, &i64)| -> Result<bool> {
            if price % book.units.tick != 0 || size % book.units.lot != 0 {
                return Err("Unknown: depth off contract lattice".into());
            }
            let q = i128::from(size)
                - own
                    .get(&(if s == 0 { 1 } else { -1 }, price))
                    .copied()
                    .unwrap_or(0);
            if q > 0 {
                b.levels[s][index] = (
                    price / book.units.tick,
                    i64::try_from(q).map_err(|_| "level overflow")? / book.units.lot,
                );
                index += 1
            }
            Ok(index == super::surface::DEPTH)
        };
        if s == 0 {
            for v in book.bids.iter().rev() {
                if add(v)? {
                    break;
                }
            }
        } else {
            for v in book.asks.iter() {
                if add(v)? {
                    break;
                }
            }
        }
        (b.price[s], b.depth[s]) = b.levels[s][0];
        if b.depth[s] <= 0 {
            return Err("Unknown: no external depth".into());
        }
    }
    let depth = b
        .levels
        .map(|side| side.iter().map(|(_, q)| *q as f64).sum::<f64>());
    b.imbalance = (depth[0] - depth[1]) / (depth[0] + depth[1]);
    Ok(b)
}
struct Cut<'a> {
    horizon: u64,
    lag: u64,
    release: u64,
    outcomes: [(Option<f64>, Option<f64>); 3],
    tilt: [f64; 2],
    post_shift: [f64; 2],
    q: Query<'a>,
    e: Economics,
    maker: MakerFee,
    old: [Option<Leg>; 2],
    queue: [Vec<(i64, f64)>; 2],
    baseline: Option<Vec<KeepValue>>,
}
fn prepare<'a>(
    surface: &'a Surface,
    c: &ControlInputs<'_>,
    m: &Model,
    valuation: Option<&mut dyn SolverWork>,
) -> Result<Cut<'a>> {
    let (h, l, release) = timing(m)?;
    if c.official_mark.price_atoms <= 0
        || c.official_mark.receive_ns > c.now_ns
        || c.isolated_basis.is_some_and(|[lo, hi]| lo > hi)
    {
        return Err("Unknown: accounting boundary".into());
    }
    if !c.aligned_depth {
        return Err("Unknown: full depth not aligned with touch and prints".into());
    }
    if c.now_ns.saturating_add(h + release) >= c.funding_review_limit_ns {
        return Err("Unknown: execution and release reach funding or clock boundary".into());
    }
    let mut b = surface.current();
    (b.pressure, b.channels) = pressure(
        m,
        &c.memory_h,
        c.features.as_deref().ok_or("Unknown: features")?,
    )?;
    if b.price != [c.touch.bid_ticks, c.touch.ask_ticks] || b.at != c.book.receive_ns {
        return Err("Unknown: surface and book disagree".into());
    }
    let mut q = surface
        .window(b, h, l, release)
        .ok_or("Unknown: insufficient paired support")?;
    let maker =
        MakerFee::new(c.contract, c.now_ns)?.with_fee_residual_law(&m.execution.fee_residual)?;
    let e = Economics {
        wealth: c.economic_wealth.ok_or("Unknown: wealth")?.lower,
        tick: c.money_per_lot_tick,
        inventory: c.inventory_lots,
    };
    let mut old = [None; 2];
    let mut queue = [vec![(0, 1.)], vec![(0, 1.)]];
    for o in c.orders.iter().filter(|o| o.remaining_lots > 0) {
        let s = usize::from(o.side < 0);
        if !o.resting || o.command_pending || o.reduce_only || old[s].is_some() {
            return Err("Unknown: unresolved existing order".into());
        }
        let k = (0..GRID)
            .find(|&k| b.px(s, k) == o.price_ticks)
            .ok_or("Unknown: working price outside evidence")?;
        old[s] = Some(Leg {
            k,
            n: o.remaining_lots,
            fee: maker
                .split_lot(o.price_ticks)
                .ok_or("Unknown: maker fee")?
                .upper,
        });
        let belief = o.queue_ahead.as_ref().ok_or("Unknown: FIFO posterior")?;
        belief.validate()?;
        queue[s].clear();
        for (z, u, w) in belief.joint_atoms() {
            if u > 0 || queue[s].len() >= super::surface::SUPPORT {
                return Err("Unknown: unreported fill or FIFO workspace".into());
            }
            queue[s].push((z, w));
        }
    }
    if queue[0].len().saturating_mul(queue[1].len()) > super::surface::SUPPORT {
        return Err("Unknown: joint FIFO work limit".into());
    }
    let law = m
        .execution
        .confirmation_latency
        .as_ref()
        .ok_or("Unknown: command law")?;
    let baseline = if let Some(work) = valuation {
        q.price_fees(e, maker, MakerFee::taker(c.contract, c.now_ns)?)
            .ok_or("Unknown: fee lattice or starting depth")?;
        // Both dimensions are bounded by SUPPORT before allocation.
        let n = queue[0].len() * queue[1].len() * q.paths();
        work.reserve(n * std::mem::size_of::<KeepValue>())?;
        let mut cache = Vec::new();
        cache.try_reserve_exact(n).map_err(|_| {
            work.refuse(super::inventory::ResourceRefusal::Memory);
            "Unknown: Keep workspace"
        })?;
        cache.resize_with(n, KeepValue::new);
        Some(cache)
    } else {
        None
    };
    Ok(Cut {
        baseline,
        horizon: h,
        lag: l,
        release,
        outcomes: std::array::from_fn(|i| {
            (law.basis[i].rejection_share, law.basis[i].termination_share)
        }),
        tilt: m.execution.price_residual.tilt,
        post_shift: m.execution.post_risk.shift(h),
        q,
        e,
        maker,
        old,
        queue,
    })
}
type Proposal = [Option<Move>; 2];
impl Cut<'_> {
    fn score(
        &self,
        a: Proposal,
        trials: usize,
        work: &mut dyn SolverWork,
    ) -> Result<(Interval, Score)> {
        let score = self.integrate(a, trials, work)?;
        Ok((score_interval(score.gain, score.error)?, score))
    }
    fn integrate(&self, a: Proposal, trials: usize, work: &mut dyn SolverWork) -> Result<Score> {
        // Conditional on the price path, venue command outcomes precede
        // service after the latency boundary. A rejection keeps the old order.
        let distribution = |s: usize| -> Result<[(Option<Move>, f64); 3]> {
            let Some(p) = a[s] else {
                return Ok([(None, 1.), (None, 0.), (None, 0.)]);
            };
            let i = if p.new.is_none() {
                1
            } else if self.old[s].is_some() {
                2
            } else {
                0
            };
            let (r, t) = self.outcomes[i];
            let reject = r.ok_or("Unknown: command rejection share")?;
            let stop = if i == 2 {
                t.ok_or("Unknown: amendment termination share")?
            } else {
                0.
            };
            Ok([
                (Some(p), (1. - reject - stop).max(0.)),
                (None, reject),
                (
                    Some(Move {
                        change: true,
                        ..Default::default()
                    }),
                    stop,
                ),
            ])
        };
        let bids = distribution(0)?;
        let asks = distribution(1)?;
        let mut result = Score::default();
        let mut variance = 0.;
        for (i, &(z0, p0)) in self.queue[0].iter().enumerate() {
            for (j, &(z1, p1)) in self.queue[1].iter().enumerate() {
                let baseline = self.baseline.as_ref().map(|cache| {
                    let start = (i * self.queue[1].len() + j) * self.q.paths();
                    &cache[start..start + self.q.paths()]
                });
                let mut conditional = 0.;
                for (bid, p) in bids {
                    for (ask, r) in asks {
                        if p * r <= 0. {
                            continue;
                        }
                        let a = [bid, ask];
                        if work.time_left().is_some_and(|t| t.is_zero()) {
                            work.refuse(super::inventory::ResourceRefusal::Work);
                            return Err("Unknown: conditional execution deadline".into());
                        }
                        work.charge(self.q.paths())?;
                        let actions = std::array::from_fn(|s| {
                            let mut v = a[s].unwrap_or_default();
                            v.old = self.old[s].map(|l| (l, [z0, z1][s]));
                            v
                        });
                        let score = self
                            .q
                            .tilted(
                                actions,
                                self.e,
                                trials,
                                self.tilt,
                                self.post_shift,
                                baseline,
                            )
                            .ok_or("Unknown: terminal depth or moments")?;
                        let w = p0 * p1 * p * r;
                        if baseline.is_some() {
                            result.maker_notional += w * score.maker_notional;
                            conditional += p * r * score.gain;
                            result.gain += w * score.gain;
                            result.error += w * score.error;
                            result.waiting += w * score.waiting;
                            result.exposure += w * score.exposure;
                            result.remaining += w * score.remaining;
                            continue;
                        }
                        for i in 0..2 {
                            result.lots[i] += w * score.lots[i];
                            result.fills[i] += w * score.fills[i];
                            result.lots2[i] += w * score.lots2[i];
                            result.mark[i] += w * score.mark[i];
                            for j in 0..2 {
                                result.cumulative[i][j] += w * score.cumulative[i][j];
                                result.sensitivity[i][j] += w * score.sensitivity[i][j];
                            }
                        }
                        result.joint += w * score.joint;
                        result.cross += w * score.cross;
                    }
                }
                variance += p0 * p1 * conditional * conditional;
            }
        }
        result.error += (variance - result.gain * result.gain).max(0.).sqrt();
        Ok(result)
    }
}
fn proposal(c: &ControlInputs<'_>, a: Proposal, b: BookCut) -> Result<Candidate> {
    let mut commands = vec![];
    let mut legs = vec![];
    let mut next = c.next_order_id;
    let mut risk = false;
    for (s, p) in a.into_iter().enumerate() {
        let Some(p) = p else { continue };
        let side = if s == 0 { 1 } else { -1 };
        let old = c
            .orders
            .iter()
            .find(|o| o.side == side && o.remaining_lots > 0);
        let (action, leg) = match (old, p.new) {
            (Some(o), None) => (
                Action::Cancel {
                    key: OrderKey {
                        id: o.order_id,
                        generation: o.generation,
                    },
                },
                JointLeg::Cancel {
                    order_id: o.order_id,
                },
            ),
            (Some(o), Some(l)) => {
                let price = b.px(s, l.k);
                let total_lots = o.filled_lots.checked_add(l.n).ok_or("quantity overflow")?;
                risk = true;
                (
                    Action::Amend {
                        key: OrderKey {
                            id: o.order_id,
                            generation: o.generation,
                        },
                        new_generation: o
                            .generation
                            .checked_add(1)
                            .ok_or("order generation overflow")?,
                        price,
                        total_lots,
                    },
                    JointLeg::Amend {
                        order_id: o.order_id,
                        price_ticks: price,
                        total_lots,
                    },
                )
            }
            (None, Some(l)) => {
                let key = OrderKey {
                    id: next,
                    generation: 0,
                };
                next = next.checked_add(1).ok_or("order id overflow")?;
                let price = b.px(s, l.k);
                risk = true;
                (
                    Action::Post {
                        key,
                        side,
                        price,
                        lots: l.n,
                    },
                    JointLeg::Post {
                        side,
                        price_ticks: price,
                        lots: l.n,
                    },
                )
            }
            _ => return Err("invalid cancel".into()),
        };
        commands.push(Command {
            id: c
                .next_command_id
                .checked_add(commands.len() as u64)
                .ok_or("command id overflow")?,
            action,
        });
        legs.push(leg)
    }
    Ok(Candidate {
        kind: CandidateKind::Joint { legs },
        plan: Plan { commands },
        risk_increasing: risk,
    })
}
fn charge_refinement(
    work: &mut dyn SolverWork,
    result: &mut Selection,
    paths: usize,
) -> Result<()> {
    let before = work.refusals();
    work.charge(paths).inspect_err(|_| {
        if result.choice.is_some()
            && work.refusals().since(before) == Some(super::inventory::ResourceRefusal::Work)
        {
            work.recovered();
            result.stopped_positive = true;
        }
    })
}
pub(crate) fn select(
    surface: &Surface,
    c: &ControlInputs<'_>,
    m: &Model,
    keep: Candidate,
    legal: impl Fn(&Candidate, &mut dyn SolverWork) -> Result<()>,
    work: &mut dyn SolverWork,
) -> Result<Selection> {
    work.reserve(super::surface::SCRATCH_BYTES)?;
    let cut = prepare(surface, c, m, Some(work))?;
    let b = cut.q.b;
    let mut result = Selection {
        valued: vec![Valued {
            candidate: keep,
            score: Interval::point(0.),
        }],
        valued_count: 1,
        ..Default::default()
    };
    // Freeze one common lot coordinate across both sides. Each price
    // still owns its exchange minimum, capacity and first-lot economics.
    let mut limits = [[None; GRID]; 2];
    let mut prices: [Vec<Leg>; 2] = Default::default();
    let mut floor = 0i64;
    let mut room = i64::MAX;
    let mut liquidity = i64::MAX;
    let mut candidates = Vec::new();
    let single = |s: usize, leg: Move| {
        let mut pair = [None; 2];
        pair[s] = Some(leg);
        pair
    };
    let order = if c.inventory_lots > 0 || (c.inventory_lots == 0 && c.ask_first) {
        [1, 0]
    } else {
        [0, 1]
    };
    for s in order {
        let stats = &mut result.coverage.sides[s];
        if cut.old[s].is_some() && c.cancel_allowed {
            candidates.push(single(
                s,
                Move {
                    change: true,
                    ..Default::default()
                },
            ))
        }
        if c.protective {
            continue;
        }
        let Some(capacity) = [c.bid_lots, c.ask_lots][s] else {
            continue;
        };
        let cap = capacity.saturating_add(cut.old[s].map_or(0, |l| l.n));
        let touch_fee = cut
            .maker
            .split_lot(b.price[s])
            .ok_or("Unknown: touch fee")?
            .upper;
        let reference = cut.q.reference(s, touch_fee, cut.e);
        let mut grid = std::array::from_fn::<_, GRID, _>(|k| k);
        if let Some(reference) = reference {
            grid.sort_by(|&i, &j| {
                (b.px(s, i) as f64 - reference)
                    .abs()
                    .total_cmp(&(b.px(s, j) as f64 - reference).abs())
            });
        }
        for k in grid {
            work.charge(1)?;
            let price = b.px(s, k);
            if (0..k).any(|previous| b.px(s, previous) == price)
                || price <= 0
                || if s == 0 {
                    price >= b.price[1]
                } else {
                    price <= b.price[0]
                }
            {
                continue;
            }
            stats.prices += 1;
            let min = c
                .contract
                .minimum_post_lots(price.checked_mul(c.tick_atoms).ok_or("price overflow")?)?;
            if min > cap {
                stats.no_legal_quantity += 1;
                continue;
            }
            let fee = if k == 0 {
                touch_fee
            } else {
                cut.maker
                    .split_lot(price)
                    .ok_or("Unknown: price fee")?
                    .upper
            };
            let leg = Leg { k, n: min, fee };
            work.charge(cut.q.paths())?;
            let Some((max_service, first)) = cut.q.first_marginal(s, leg, cut.e) else {
                stats.uncovered += 1;
                continue;
            };
            if max_service == 0 && cut.old[s].is_none() {
                // No observed service cannot certify a zero population fill rate.
                stats.uncovered += 1;
                result.coverage.no_service += 1;
                continue;
            }
            floor = floor.max(min);
            room = room.min(cap);
            liquidity = liquidity.min(b.depth[s]);
            prices[s].push(leg);
            // Above observed service a fresh post has identical path fills.
            // Amendments must still consider the outstanding generation.
            let refine_cap = if cut.old[s].is_none() {
                cap.min(max_service.max(min))
            } else {
                cap
            };
            limits[s][k] = Some((leg, refine_cap, first));
        }
    }
    // A position or working order supplies a natural size proposal.
    // Empty books of our own start at the common exchange minimum.
    let anchor = cut
        .old
        .iter()
        .flatten()
        .map(|l| l.n)
        .max()
        .unwrap_or(0)
        .max(c.inventory_lots.saturating_abs());
    let reference = anchor.max(floor).min(room).min(liquidity.max(floor));
    result.coverage.reference_lots = if prices.iter().all(Vec::is_empty) { 0 } else { reference };
    result.coverage.matched_rows = cut.q.paths();
    let unchanged = |s: usize, l: Leg| cut.old[s].is_some_and(|o| o.k == l.k && o.n == l.n);
    // Each price is queried at the common size and its own legal floor.
    // If a common lot is infeasible on one side, retain its minimum.
    for size in [Some(reference), None] {
        for idx in 0..prices[0].len().max(prices[1].len()) {
            for s in order {
                let Some(&leg) = prices[s].get(idx) else {
                    continue;
                };
                let n = size.unwrap_or(leg.n);
                if n < leg.n || (size.is_none() && reference == n) {
                    continue;
                }
                let l = Leg { n, ..leg };
                if !unchanged(s, l) {
                    candidates.push(single(s, Move::post(l)));
                }
            }
        }
    }
    // Freeze a conservative family size before reading gains. Per price
    // there are at most reference, minimum, stationary, service endpoint,
    // inventory zero, old remainder and capacity. Only one leading price
    // pair can add four joint lattice neighbours and eight new singles.
    let widths =
        [0, 1].map(|s| prices[s].len() + usize::from(cut.old[s].is_some() && c.cancel_allowed));
    let count = 1
        + candidates.len()
        + 5 * (prices[0].len() + prices[1].len())
        + widths[0] * widths[1]
        + if !prices[0].is_empty() && !prices[1].is_empty() {
            12
        } else {
            0
        };
    result.coverage.plans = 1;
    result.coverage.valued = 1;
    let mut seen = [[false; GRID]; 2];
    if c.now_ns.saturating_add(cut.horizon + cut.release)
        >= super::publication::fee_schedule_until(c.contract, c.now_ns)?.unwrap_or(u64::MAX)
    {
        return Err("Unknown: fee schedule changes within execution horizon".into());
    }
    let mut singles: [Vec<(Move, bool)>; 2] = [Vec::new(), Vec::new()];
    let mut volume: f64 = 0.;
    let mut capacity = [None; 3];
    let mut rank = [[f64::NEG_INFINITY; GRID]; 2];
    let mut promising = [[false; GRID]; 2];
    let mut best_leg: [[Option<(Move, f64)>; GRID + 1]; 2] = [[None; GRID + 1]; 2];
    let mut best_rejected = f64::NEG_INFINITY;
    result.coverage.visited = 1;
    'search: for phase in 0..3 {
        if phase == 1 {
            for s in order {
                prices[s].sort_by(|x, y| rank[s][y.k].total_cmp(&rank[s][x.k]));
                for &leg in &prices[s] {
                    let k = leg.k;
                    let (_, cap, first) = limits[s][k].unwrap();
                    let reducing =
                        (s == 1 && c.inventory_lots > 0) || (s == 0 && c.inventory_lots < 0);
                    if !promising[s][k] && first <= 0. && !reducing && cut.old[s].is_none() {
                        continue;
                    }
                    if cap == leg.n {
                        continue;
                    }
                    if let Err(reason) = charge_refinement(work, &mut result, cut.q.paths()) {
                        if result.stopped_positive {
                            break 'search;
                        }
                        return Err(reason);
                    }
                    let mut sizes = cut.q.sizes(s, k, leg.n, cap, leg.fee, cut.e);
                    if let Some(old) = cut.old[s] {
                        sizes.push(old.n);
                    }
                    if reducing {
                        sizes.push(c.inventory_lots.saturating_abs());
                    }
                    sizes.push(cap);
                    sizes.sort_unstable();
                    sizes.dedup();
                    for n in sizes {
                        if n <= leg.n || n > cap || n == reference {
                            continue;
                        }
                        let l = Leg { n, ..leg };
                        if !unchanged(s, l) {
                            candidates.push(single(s, Move::post(l)));
                        }
                    }
                }
            }
        }
        if phase == 2 {
            // One admitted size per price, plus the separately priced
            // cancel. Do not multiply the two sides' quantity lists.
            let mut leaders = [Vec::new(), Vec::new()];
            for s in 0..2 {
                leaders[s].extend(best_leg[s].iter().flatten().copied());
                leaders[s].sort_by(|x, y| y.1.total_cmp(&x.1));
            }
            let mut leading = None;
            for &(bid, _) in &leaders[0] {
                for &(ask, _) in &leaders[1] {
                    if let (Some(x), Some(y)) = (bid.new, ask.new) {
                        if b.px(0, x.k) >= b.px(1, y.k) {
                            continue;
                        }
                        leading.get_or_insert([x, y]);
                    }
                    candidates.push([Some(bid), Some(ask)]);
                }
            }
            if let Some(legs) = leading {
                let bounds = [0, 1].map(|s| limits[s][legs[s].k].unwrap());
                let min = bounds.map(|v| v.0);
                let max = bounds.map(|v| v.1);
                if min.map(|l| l.n) != max {
                    if let Err(reason) = charge_refinement(work, &mut result, cut.q.paths()) {
                        if result.stopped_positive {
                            break 'search;
                        }
                        return Err(reason);
                    }
                    let old = [0, 1].map(|s| {
                        cut.old[s].and_then(|l| {
                            cut.queue[s]
                                .iter()
                                .max_by(|x, y| x.1.total_cmp(&y.1))
                                .map(|&(z, _)| (l, z))
                        })
                    });
                    for lots in cut.q.joint_sizes(min, max, old, cut.e) {
                        let pair = [0, 1].map(|s| Leg {
                            n: lots[s],
                            ..min[s]
                        });
                        if pair != legs && !(0..2).any(|s| unchanged(s, pair[s])) {
                            candidates.push(pair.map(|l| Some(Move::post(l))));
                        }
                    }
                }
            }
            result.coverage.pairs = candidates.len() as u64;
        }
        result.coverage.plans += candidates.len() as u64;
        for [bid, ask] in candidates.drain(..) {
            if result.choice.is_some()
                && (work.remaining() == 0
                    || work.time_left().is_some_and(|t| {
                        t <= work.elapsed()
                            / u32::try_from(result.coverage.visited).unwrap_or(u32::MAX)
                    }))
            {
                result.stopped_positive = true;
                break 'search;
            }
            result.coverage.visited += 1;

            let a = [bid, ask];
            // Individual proposals precede every pair. A failed or unidentified
            // single cannot become admissible by retrying it on the same cut.
            let single = (bid.is_some() != ask.is_some()).then(|| {
                let s = usize::from(bid.is_none());
                singles[s].push((a[s].unwrap(), false));
                s
            });
            let candidate = proposal(c, a, b)?;
            if !mandate_permits(c, &candidate.plan) {
                result.coverage.mandate_refused += 1;
                result.coverage.refused += 1;
                continue;
            }
            if candidate.plan.commands.len() > c.request_headroom as usize
                || !quota_admits(c, &candidate.plan, &mut capacity)?
            {
                result.coverage.quota_refused += 1;
                result.coverage.refused += 1;
                continue;
            }
            let before = work.refusals();
            // A later candidate cannot invalidate a fully priced and admitted
            // plan. Only a work stop is recoverable here. Allocation failures
            // still abort; the commit and dispatch deadlines remain independent.
            let finish = |work: &mut dyn SolverWork, result: &mut Selection| {
                if result.choice.is_some()
                    && work.refusals().since(before)
                        == Some(super::inventory::ResourceRefusal::Work)
                {
                    work.recovered();
                    result.stopped_positive = true;
                    result.coverage.visited -= 1;
                    true
                } else {
                    false
                }
            };
            if let Err(reason) = legal(&candidate, work) {
                if finish(work, &mut result) {
                    break 'search;
                }
                if work.refused_since(before) {
                    return Err(reason);
                }
                result.coverage.refused += 1;
                continue;
            }
            if bid.is_some() && ask.is_some() {
                let mut safe = true;
                for s in 0..2 {
                    let leg = a[s].unwrap();
                    let ok = if let Some((_, ok)) = singles[s].iter().find(|(p, _)| *p == leg) {
                        *ok
                    } else {
                        let mut one = [None; 2];
                        one[s] = Some(leg);
                        let plan = proposal(c, one, b)?;
                        if !mandate_permits(c, &plan.plan)
                            || plan.plan.commands.len() > c.request_headroom as usize
                            || !quota_admits(c, &plan.plan, &mut capacity)?
                        {
                            singles[s].push((leg, false));
                            safe = false;
                            break;
                        }
                        let ok = match legal(&plan, work).and_then(|_| cut.score(one, count, work))
                        {
                            Ok((interval, _)) => interval.lower > 0.,
                            Err(_) if finish(work, &mut result) => break 'search,
                            Err(reason) if work.refused_since(before) => return Err(reason),
                            Err(_) => false,
                        };
                        singles[s].push((leg, ok));
                        ok
                    };
                    if !ok {
                        safe = false;
                        break;
                    }
                }
                if !safe {
                    result.coverage.unsafe_pair += 1;
                    result.coverage.refused += 1;
                    continue;
                }
            }
            let (score, moments) = match cut.score(a, count, work) {
                Ok(v) => v,
                Err(reason) => {
                    if finish(work, &mut result) {
                        break 'search;
                    }
                    if work.refused_since(before) {
                        return Err(reason);
                    }
                    result.model_unidentified = true;
                    result.omitted_count += 1;
                    if result.omitted.is_empty() {
                        result.omitted.push((candidate, reason))
                    }
                    continue;
                }
            };
            let Interval { lower, upper } = score;
            if lower <= 0. {
                if moments.gain > 0. {
                    result.coverage.uncertain_gain += 1;
                } else {
                    result.coverage.nonpositive_gain += 1;
                }
                if lower > best_rejected {
                    best_rejected = lower;
                    result.coverage.best_rejected_pico = Some(
                        [moments.gain, lower].map(|v| (v * 1e12).round() as i64),
                    );
                }
            }
            if let Some(s) = single {
                singles[s].last_mut().unwrap().1 = lower > 0.;
                let leg = a[s].unwrap();
                let k = leg.new.map_or(GRID, |l| l.k);
                if k < GRID && phase == 0 {
                    rank[s][k] = rank[s][k].max(lower);
                    promising[s][k] |= moments.gain > 0.;
                }
                if lower > 0. && best_leg[s][k].is_none_or(|(_, v)| lower > v) {
                    best_leg[s][k] = Some((leg, lower));
                }
            }
            if bid.is_some() && ask.is_some() {
                result.coverage.pairs_valued += 1
            }
            result.valued_count += 1;
            result.coverage.valued += 1;
            for s in 0..2 {
                if let Some(l) = a[s].and_then(|m| m.new) {
                    if !seen[s][l.k] {
                        seen[s][l.k] = true;
                        result.coverage.sides[s].valued += 1
                    }
                    if lower <= 0. && upper > 0. {
                        result.numerical_unresolved_posts[1 - s] = true
                    }
                }
            }
            if lower <= 0. && upper > 0. {
                result.numerical_unresolved = true
            }
            let turnover = moments.maker_notional;
            let v = Valued { candidate, score };
            let best = result.valued.last().unwrap().score.lower;
            if lower > best
                || (best > 0.
                    && lower == best
                    && c.volume_rate.is_some_and(|v| v > 0.)
                    && volume.is_finite()
                    && turnover.is_finite()
                    && turnover > volume)
            {
                volume = turnover;
                result.diagnostics = [
                    turnover,
                    moments.waiting,
                    moments.exposure,
                    moments.remaining,
                ]
                .iter()
                .all(|v| v.is_finite() && *v >= 0.)
                .then_some(super::select::QuoteDiagnostics {
                    maker_notional: turnover,
                    release_wait_seconds: moments.waiting,
                    inventory_lots_squared_seconds: moments.exposure,
                    terminal_lots: moments.remaining,
                });
                if let Some(old) = result.valued.get(1) {
                    result.runner_up_upper = result.runner_up_upper.max(old.score.upper)
                }
                result.valued.truncate(1);
                result.valued.push(v);
                result.choice = Some(1)
            } else {
                result.runner_up_upper = result.runner_up_upper.max(upper)
            }
        }
    }
    if result.coverage.sides.iter().any(|s| s.uncovered > 0) {
        result.model_unidentified = true
    }
    Ok(result)
}
pub(crate) fn forecasts(
    surface: &Surface,
    c: &ControlInputs<'_>,
    m: &Model,
    d: &Decision,
    mut orders: Vec<OrderFillForecast>,
    work: &mut dyn SolverWork,
) -> Result<FillForecastOutcome> {
    work.reserve(super::surface::SCRATCH_BYTES)?;
    let mut cut = prepare(surface, c, m, None)?;
    let mut a = [None, None];
    if let Some(chosen) = d.chosen() {
        for cmd in &chosen.candidate.plan.commands {
            match &cmd.action {
                Action::Cancel { key } => {
                    let o = c
                        .orders
                        .iter()
                        .find(|o| o.order_id == key.id)
                        .ok_or("cancel target")?;
                    a[usize::from(o.side < 0)] = Some(Move {
                        change: true,
                        ..Default::default()
                    })
                }
                Action::Post { .. } | Action::Amend { .. } => {
                    let id = match &cmd.action {
                        Action::Post { key, .. } | Action::Amend { key, .. } => key.id,
                        _ => unreachable!(),
                    };
                    let o = orders
                        .iter()
                        .find(|o| o.order_id == id)
                        .ok_or("missing forecast target")?;
                    let s = usize::from(o.side < 0);
                    let k = (0..GRID)
                        .find(|&k| cut.q.b.px(s, k) == o.price_ticks)
                        .ok_or("unsupported forecast price")?;
                    // Exposure covers both generations. Only the requested
                    // remainder is executable on the accepted amend branch.
                    let n = match &cmd.action {
                        Action::Amend {
                            key, total_lots, ..
                        } => {
                            let old = c
                                .orders
                                .iter()
                                .find(|p| p.order_id == key.id && p.generation == key.generation)
                                .ok_or("missing amended generation")?;
                            total_lots
                                .checked_sub(old.filled_lots)
                                .filter(|n| *n > 0)
                                .ok_or("invalid amended remainder")?
                        }
                        _ => o.lots,
                    };
                    a[s] = Some(Move::post(Leg { k, n, fee: 0. }))
                }
                _ => return Err("protective command forecast".into()),
            }
        }
    }
    let score = cut.integrate(a, 1, work)?;
    let applied = cut.tilt;
    cut.tilt = [0.; 2];
    // A post shift has no effect on an existing order or an idle side.
    let unchanged = applied == cut.tilt
        && (0..2).all(|s| {
            cut.post_shift[s] == 0. || cut.old[s].is_some() || a[s].is_none_or(|p| p.new.is_none())
        });
    cut.post_shift = [0.; 2];
    let base = if unchanged {
        score
    } else {
        cut.integrate(a, 1, work)?
    };
    let (h, lag) = (cut.horizon, cut.lag);
    for o in &mut orders {
        let s = usize::from(o.side < 0);
        o.endpoint_ns = c.now_ns.checked_add(h).ok_or("forecast time")?;
        let trace = |v: &Score| {
            Some(super::select::FillTrace {
                levels: vec![
                    (lag, v.cumulative[s][0]),
                    (lag + (h - lag) / 2, v.cumulative[s][1]),
                    (h, v.fills[s]),
                ],
            })
        };
        o.base = Some(FillForecastMoments {
            probability: base.fills[s].clamp(0., 1.),
            lots: base.lots[s],
            lots_squared: base.lots2[s],
            lot_mark_ticks: base.mark[s],
            lot_mark_sensitivity: Some(base.sensitivity[s]),
            applied_tilt: Some([0.; 2]),
            error: 0.,
            trace: trace(&base),
        });
        o.corrected = Some(FillForecastMoments {
            probability: score.fills[s].clamp(0., 1.),
            lots: score.lots[s],
            lots_squared: score.lots2[s],
            lot_mark_ticks: score.mark[s],
            lot_mark_sensitivity: Some(score.sensitivity[s]),
            applied_tilt: Some(applied),
            error: 0.,
            trace: trace(&score),
        });
    }
    let joint = (orders.len() == 2).then_some(JointFillForecast {
        probability: score.joint.clamp(0., 1.),
        lots: score.cross,
        error: 0.,
    });
    Ok(FillForecastOutcome {
        orders,
        joint,
        corrected_error: None,
        base_error: None,
        corrected_refusal: None,
        response_refusal: None,
        queue_states: (cut.queue[0].len() * cut.queue[1].len()) as u64,
    })
}
