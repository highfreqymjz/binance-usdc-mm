//! At a flat, projected opening only silent command/condition moves can
//! precede a public exit. Collapse the marked exits to conditional utility
//! BEFORE integrating the remaining clocks. No graph of future prices,
//! phase-by-mark Cartesian product or persistent wealth grid is needed.
use super::*;
use crate::control::{
    inventory::with_workspace,
    kernel::generator::RowStatus,
    local::{Cash, Row, buffer},
    value::reward_moments::{RewardEdge, pmf_interval},
};
use Interval as I;

fn zero() -> I {
    I::point(0.)
}

/// Cash of the incoming event and the continuation under this particular
/// economic successor. Distinct successors never share a price or markout.
/// If several marks reach one successor, retain both conditional moments.
fn conditional(edge: &RewardEdge, end: Cash) -> Result<Cash> {
    if let Some(cash) = edge.common_cash {
        return end.shifted(cash);
    }
    let mean = edge.first.div_positive(edge.rate_bounds)?;
    let second = edge.second.div_positive(edge.rate_bounds)?;
    Ok(Cash {
        mean: mean.add(end.mean)?,
        second: second
            .add(mean.mul(end.mean)?.scale(2.)?)?
            .add(end.second)?
            .max(zero()),
    })
}

struct Phase {
    root: usize,
    rate: I,
    paid: I,
    begin: usize,
    end: usize,
    terminal: I,
}

struct Values {
    scores: Vec<Option<I>>,
    second: I,
}

fn evaluate(
    rows: &[Row],
    ends: &[Option<Cash>],
    wealth: I,
    duration: I,
    work: &mut dyn SolverWork,
) -> Result<Values> {
    if rows.len() != ends.len() || rows.is_empty() || duration.lower < 0. {
        return Err("invalid opening support".into());
    }
    duration.validate()?;
    let mut scores = buffer(rows.len(), None, work)?;
    let mut slots = buffer(rows.len(), None, work)?;
    let mut count = 0usize;
    let mut links = 0usize;
    for (i, row) in rows.iter().enumerate() {
        if ends[i].is_none() {
            continue;
        }
        work.charge(row.marks.len() + 1)?;
        if row.flow != zero() {
            return Err("nonzero pre-exit running cash".into());
        }
        if !row.marks.is_empty() {
            slots[i] = Some(count);
            count += 1;
        }
        for e in &row.marks {
            e.validate(rows.len())?;
            if ends[e.target].is_none() {
                return Err("opening certification omitted a reachable successor".into());
            }
            if !rows[e.target].marks.is_empty() {
                if e.first != zero() || e.second != zero() {
                    return Err("paid transient opening".into());
                }
                if e.target != i {
                    links += 1;
                }
            }
        }
    }
    reserve_solver_items::<Phase>(work, count)?;
    reserve_solver_items::<(usize, I)>(work, links)?;
    let mut phases = Vec::with_capacity(count);
    let mut moves = Vec::with_capacity(links);
    let mut nu = 0_f64;
    let mut hull = zero();
    let mut second = zero();
    for (i, row) in rows.iter().enumerate() {
        if ends[i].is_none() {
            continue;
        }
        work.charge(row.marks.len() + 1)?;
        let end = ends[i].ok_or("missing opening terminal")?;
        let terminal = end.utility(wealth)?;
        scores[i] = Some(terminal);
        second = second.hull(end.second);
        if row.marks.is_empty() {
            continue;
        }
        hull = hull.hull(terminal);
        let (mut rate, mut paid) = (zero(), zero());
        let begin = moves.len();
        for e in &row.marks {
            if e.target == i {
                continue;
            } // proved zero-cash self mark
            rate = rate.add(e.rate_bounds)?;
            if let Some(target) = slots[e.target] {
                moves.push((target, e.rate_bounds));
            } else {
                let cash = conditional(e, ends[e.target].ok_or("missing opening successor")?)?;
                let utility = cash.utility(wealth)?;
                second = second.hull(cash.second);
                hull = hull.hull(utility);
                paid = paid.weighted(e.rate_bounds, utility)?;
            }
        }
        nu = nu.max(rate.upper);
        phases.push(Phase {
            root: i,
            rate,
            paid,
            begin,
            end: moves.len(),
            terminal,
        });
    }
    // No active successor: analytic competing risks including no arrival.
    if moves.is_empty() {
        for p in &phases {
            let (stay, held, _) = crate::control::absorption::truncated_clock(duration, p.rate)?;
            scores[p.root] = Some(p.terminal.mul(stay)?.weighted(held, p.paid)?);
        }
        return Ok(Values { scores, second });
    }

    // Only the compact zero-cash clock chain remains. Each power stores
    // expected utility at k virtual events and probability still active.
    // Beyond k, changing the endpoint can affect only surviving paths.
    let clock = I::point(nu);
    let mu = duration.mul(clock)?;
    let center = mu.midpoint();
    let offset = mu.sub(I::point(center))?;
    let span = I::point(hull.upper).sub(I::point(hull.lower))?;
    let timing = span.scale(offset.upper.max(-offset.lower).min(1.))?;
    let one = I::point(1.);
    let mut current = buffer(count, [zero(), one], work)?;
    let mut next = buffer(count, [zero(); 2], work)?;
    let mut sums = buffer(count, zero(), work)?;
    for (p, v) in phases.iter_mut().zip(&mut current) {
        v[0] = p.terminal;
        p.rate = one.sub(p.rate.div_positive(clock)?)?.probability()?;
        p.paid = p.paid.div_positive(clock)?;
    }
    for (_, rate) in &mut moves {
        *rate = rate.div_positive(clock)?.probability()?;
    }
    let mut mass = zero();
    let mut k = 0u64;
    let step = count
        .saturating_mul(3)
        .saturating_add(links)
        .saturating_add(1);
    loop {
        work.charge(step)?;
        let pmf = pmf_interval(crate::control::value::poisson_pmf(k, center))?;
        mass = mass.add(pmf)?.probability()?;
        let tail = one.sub(mass)?.probability()?;
        let mut alive = 0_f64;
        for (sum, [value, survival]) in sums.iter_mut().zip(&current) {
            *sum = sum.weighted(pmf, *value)?;
            alive = alive.max(survival.upper);
        }
        // Precision controls work only. Every early stop pays the full
        // remaining survival bound and the clock rounding error.
        if tail.upper * alive <= f64::EPSILON.sqrt()
            || work.remaining() < step
            || (k as f64 > center && pmf.upper < f64::EPSILON)
        {
            for ((p, sum), [value, survival]) in phases.iter().zip(&sums).zip(&current) {
                let error = timing.add(span.mul(tail)?.mul(*survival)?)?.upper;
                scores[p.root] = Some(
                    sum.weighted(tail, *value)?
                        .add(I::new(-error, error)?)?
                        .clamp(hull.lower, hull.upper)?,
                );
            }
            break;
        }
        for (i, p) in phases.iter().enumerate() {
            let mut value = p.paid.weighted(p.rate, current[i][0])?;
            let mut survival = p.rate.mul(current[i][1])?;
            for &(target, weight) in &moves[p.begin..p.end] {
                value = value.weighted(weight, current[target][0])?;
                survival = survival.weighted(weight, current[target][1])?;
            }
            next[i] = [
                value.clamp(hull.lower, hull.upper)?,
                survival.probability()?,
            ];
        }
        std::mem::swap(&mut current, &mut next);
        k = k.checked_add(1).ok_or("opening clock overflow")?;
    }
    Ok(Values { scores, second })
}

pub(crate) struct Cut {
    representatives: Arc<Representatives>,
    wealth: I,
    values: Values,
    scope: Arc<()>,
    at: u64,
    readable: usize,
}

impl Cut {
    pub(super) fn build(
        shared: &SharedOrdinary,
        inputs: &ReleaseInputs<'_>,
        merged: Option<crate::control::condition::projection::Projection>,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        if !project_opening(inputs) || !continuous_reference(inputs) {
            return Err("Unknown: unsupported opening calendar".into());
        }
        let rows = shared.rows.reward_rows()?;
        let physical = &shared.representatives;
        if rows.len() != physical.len() || rows.len() != shared.rows.status.len() {
            return Err("Unknown: opening rows incomplete".into());
        }
        // A first-exit certificate never substitutes for a missing command
        // phase. Propagate missing evidence through the generator's CSR.
        let boundary = boundary_certificates(inputs, &shared.rows, physical, inputs.now_ns, work)?;
        let at_end = boundary_window(inputs, inputs.operating_end_ns)?;
        let mut ends = buffer(rows.len(), None, work)?;
        let mut complete = true;
        for (i, row) in rows.iter().enumerate() {
            work.charge(1 + row.marks.len())?;
            let node = &physical.nodes[i];
            let state = node.state();
            let built = shared.rows.status[i] == RowStatus::Built;
            let silent = inputs.law.silent_depth(&state);
            if (!built && (silent || !row.marks.is_empty()))
                || matches!(shared.rows.status[i], RowStatus::Missing(_))
                || row.flow != zero()
                || (built && !row.settled && !silent)
                || row.marks.iter().any(|e| {
                    rows.get(e.target).is_none_or(|r| {
                        !r.marks.is_empty() && (e.first != zero() || e.second != zero())
                    })
                })
            {
                complete = false;
                continue;
            }
            let cert = if built {
                let before = work.refusals();
                match inputs
                    .law
                    .boundary_certificate(&state, at_end, inputs, work)
                {
                    Err(reason)
                        if reason.starts_with("Unknown:") && !work.refused_since(before) =>
                    {
                        None
                    }
                    other => other?,
                }
            } else {
                boundary[i]
            };
            if let Some(cert) = cert {
                cert.validate()?;
                ends[i] = Some(cert.moments);
            } else {
                complete = false;
            }
        }
        drop_buffer(work, boundary);
        if !complete {
            let mut valid = buffer(rows.len(), false, work)?;
            for (v, end) in valid.iter_mut().zip(&ends) {
                *v = end.is_some();
            }
            let (keep, cause) = shared.rows.certified_with(&valid, |i| valid[i], work)?;
            drop_buffer(work, valid);
            drop_buffer(work, cause);
            for (end, ok) in ends.iter_mut().zip(&keep) {
                if !ok {
                    *end = None;
                }
            }
            drop_buffer(work, keep);
        }
        let duration = disposal_duration(inputs.now_ns, inputs.operating_end_ns)?;
        let mut values = with_workspace(
            work,
            |v: &Values| vec_heap(&v.scores),
            |work| evaluate(rows, &ends, inputs.wealth, duration, work),
        )?;
        drop_buffer(work, ends);
        // Continuous memory and the projected law share a mandate. Cover
        // both at each physical root, without a second valuation pass.
        let mut readable = 0;
        let window = boundary_window(inputs, inputs.now_ns)?;
        for (i, node) in physical.nodes.iter().enumerate() {
            work.charge(1)?;
            if node.exposure <= 0. || shared.rows.status[i] != RowStatus::Built {
                values.scores[i] = None;
                continue;
            }
            let Some(score) = values.scores[i] else {
                continue;
            };
            if let Some(counts) = merged {
                let before = work.refusals();
                let bound =
                    match inputs
                        .law
                        .merged_root(&node.state(), window, inputs, counts, work)
                    {
                        Err(reason)
                            if reason.starts_with("Unknown:") && !work.refused_since(before) =>
                        {
                            None
                        }
                        other => other?,
                    };
                let Some(bound) = bound else {
                    values.scores[i] = None;
                    continue;
                };
                values.scores[i] = Some(score.hull(bound.utility(inputs.wealth)?));
                values.second = values.second.hull(bound.second);
            }
            readable += 1;
        }
        Ok(Self {
            representatives: Arc::clone(physical),
            wealth: inputs.wealth,
            values,
            scope: Arc::new(()),
            at: inputs.now_ns,
            readable,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.readable
    }

    pub(crate) fn read(&self, stage: &Staged, now: u64) -> Result<ValueRead> {
        if now != self.at || (stage.error != 0. && !stage.support_only) {
            return Err("Unknown: opening cut changed".into());
        }
        let mut atoms = Vec::with_capacity(stage.states.len());
        for b in &stage.states {
            if b.mass == 0. {
                continue;
            }
            if b.wealth != Some(self.wealth)
                || b.cash != zero()
                || !(b.mass > 0. && b.mass.is_finite())
            {
                return Err("Unknown: opening branch changed".into());
            }
            let row = self
                .representatives
                .index(&b.state)
                .filter(|&i| self.representatives.nodes[i].exposure > 0.)
                .ok_or("Unknown: opening state outside support")?;
            atoms.push(Payoff {
                origin: atoms.len(),
                by_origin: 0,
                row,
                wealth: self.wealth,
                cash: b.cash,
                second: self.values.second,
                mass: I::point(b.mass),
                utility: self.values.scores[row]
                    .ok_or("Unknown: uncertified opening dependency")?,
            });
        }
        ValueRead::mix(&self.scope, atoms, f64::INFINITY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::decide::{advantage, score_interval, score_read};
    fn row(entries: &[(usize, f64, f64)]) -> Row {
        let mut row = Row {
            settled: entries.is_empty(),
            price: None,
            flow: zero(),
            marks: vec![],
        };
        for &(target, rate, cash) in entries {
            if row.marks.last().is_none_or(|e| e.target != target) {
                row.marks.push(RewardEdge::new(target));
            }
            row.marks
                .last_mut()
                .unwrap()
                .absorb(rate, I::point(cash))
                .unwrap();
        }
        row
    }

    fn solve(rows: &[Row], cash: &[f64], t: f64) -> Values {
        let ends = cash
            .iter()
            .map(|&x| Some(Cash::deterministic(I::point(x)).unwrap()))
            .collect::<Vec<_>>();
        evaluate(
            rows,
            &ends,
            I::point(100.),
            I::point(t),
            &mut 1_000_000usize,
        )
        .unwrap()
    }

    fn paired(values: &Values) -> I {
        let scope = Arc::new(());
        let staged = Staged {
            source: None,
            support_only: false,
            states: vec![],
            error: 0.,
        };
        let score = |row| {
            let payoff = Payoff {
                origin: 0,
                by_origin: 0,
                row,
                wealth: I::point(100.),
                cash: zero(),
                second: values.second,
                mass: I::point(1.),
                utility: values.scores[row].unwrap(),
            };
            score_read(&staged, ValueRead::mix(&scope, vec![payoff], f64::INFINITY)).unwrap()
        };
        let (a, e) = advantage(&score(0), &score(1)).unwrap();
        score_interval(a, e).unwrap().scale(100.).unwrap()
    }

    fn through_generator(good: f64, ahead: u64, fee: i64, tail: f64) -> (I, I) {
        check_generator(good, ahead, fee, tail, false)
    }

    #[test]
    fn pending_posts_only_earn_after_installation() {
        for good in [1., 9.] {
            let (observed, _) = check_generator(good, 0, 0, 0., true);
            let p = 0.5 * (-1_f64).exp_m1().powi(2);
            let exact = p * (good * 100. * 0.01_f64.ln_1p() - (10. - good) * 1.005) / 10.;
            assert!(
                observed.contains(exact) && observed.width() < 1e-6,
                "{observed:?} expected {exact}"
            );
        }
    }

    fn check_generator(good: f64, ahead: u64, fee: i64, tail: f64, pending: bool) -> (I, I) {
        use crate::control::{
            kernel::{joint_fill::EventPricing, market_events::hawkes_witness::witness},
            reward::MakerFee,
        };
        witness(good, tail, ahead, fee, pending, |contract, state, law| {
            let now = 1_000_000;
            let wealth = I::point(100.);
            let maker_fee = MakerFee::new(contract, now).unwrap();
            let pricing = EventPricing {
                contract,
                maker_fee,
                taker_fee: None,
            };
            let economics = RowEconomics {
                pricing,
                tick_atoms: 1,
                segment_ns: now,
            };
            let disposal = RowEconomics {
                pricing: EventPricing {
                    taker_fee: Some(MakerFee::taker(contract, now).unwrap()),
                    ..pricing
                },
                tick_atoms: 1,
                segment_ns: now,
            };
            let stage = |state| Staged {
                source: None,
                support_only: false,
                error: 0.,
                states: vec![Branch {
                    state,
                    wealth: Some(wealth),
                    cash: zero(),
                    mass: 1.,
                }],
            };
            let mut idle = state;
            idle.core.orders = [None; 2];
            idle.core.pending = [None; 2];
            let baseline = [stage(idle)];
            let candidates = [vec![stage(state)]];
            let reference = ReferencePolicy {
                tick_atoms: 1,
                absorption: None,
            };
            let inputs = ReleaseInputs {
                first_frontier: true,
                protective: false,
                widened: false,
                reprice: true,
                prior_values: None,
                prior_rows: None,
                market_clock_ns: None,
                track_volume: false,
                law,
                economics: &economics,
                disposal_economics: &disposal,
                contract,
                baseline: &baseline,
                candidates: &candidates,
                publication_reserve_ns: 0,
                refine_ranking: false,
                incumbent: None,
                same_bookings: false,
                wealth,
                exposure_ended: None,
                now_ns: now,
                operating_end_ns: now + 100_000_000,
                bridge_ns: now + 50_000_000,
                cutoff_ns: now + 110_000_000,
                funding: &[],
                budget: 0.01,
                rolling: true,
                reference: &reference,
            };
            let mut work = 10_000_000usize;
            if pending {
                // The two-sided Post can reach a short fill after both
                // commands resolve. A bid-only Post cannot. Invalidate
                // only that exit and its complete reverse closure.
                let mut bid = state;
                bid.core.pending[1] = None;
                let both = stage(state);
                let single = stage(bid);
                let batch = [vec![both.clone()], vec![single.clone()]];
                let mixed = ReleaseInputs {
                    candidates: &batch,
                    ..inputs
                };
                let mut graph = SharedOrdinary::build(&mixed, &mut work).unwrap();
                let full = Cut::build(&graph, &mixed, None, &mut work).unwrap();
                let before = full.read(&single, now).unwrap().value;
                assert!(full.read(&both, now).is_ok());
                let lost = graph
                    .representatives
                    .nodes
                    .iter()
                    .position(|node| {
                        let s = node.state();
                        s.print_exit
                            && s.core.inventory < 0
                            && s.core.pending.iter().all(Option::is_none)
                    })
                    .unwrap();
                Arc::get_mut(&mut graph.rows).unwrap().status[lost] =
                    RowStatus::Missing("missing short continuation".into());
                let partial = Cut::build(&graph, &mixed, None, &mut work).unwrap();
                assert_eq!(partial.len(), 2);
                assert!(partial.read(&baseline[0], now).is_ok());
                assert!(partial.read(&both, now).is_err());
                let select = |cut: &Cut| {
                    use crate::control::decide::{Exposure, LocalScan};
                    let plans = LocalScan::staged_posts(&[
                        baseline[0].clone(),
                        both.clone(),
                        single.clone(),
                    ]);
                    let exposure = Exposure {
                        proposals: vec![],
                        baseline: baseline.to_vec(),
                        candidates: batch.to_vec(),
                        wealth: Some(wealth),
                        ended: None,
                        interrupted: false,
                    };
                    plans.read(exposure, cut, now, &mut 1_000_000usize)
                };
                let selection = select(&partial).unwrap();
                assert_eq!(selection.valued_count, 2);
                assert_eq!(selection.omitted_count, 1);
                assert!(selection.choice.is_none());
                let after = partial.read(&single, now).unwrap().value;
                assert!(after.lower <= before.upper && after.upper >= before.lower);
                let mut joint = single.clone();
                joint.states.extend_from_slice(&both.states);
                assert!(partial.read(&joint, now).is_err());
                joint.states[1].mass = 0.;
                assert_eq!(partial.read(&joint, now).unwrap().value, after);
                let keep = graph.representatives.index(&idle).unwrap();
                Arc::get_mut(&mut graph.rows).unwrap().status[keep] =
                    RowStatus::Missing("missing Keep".into());
                let lost_keep = Cut::build(&graph, &mixed, None, &mut work).unwrap();
                assert!(lost_keep.read(&baseline[0], now).is_err());
                assert!(matches!(select(&lost_keep),Err(e) if e.starts_with("Unknown:")));
            }
            let graph = SharedOrdinary::build(&inputs, &mut work).unwrap();
            let rows = graph.rows.reward_rows().unwrap();
            let root = graph.representatives.index(&state).unwrap();
            if pending {
                assert!((rows[root].marks.iter().map(|e| e.rate).sum::<f64>() - 44.).abs() < 1e-12);
            } else {
                assert_eq!(
                    rows[root].marks.len(),
                    (if ahead == 0 { 2 } else { 1 }) + usize::from(tail > 0.)
                );
                assert!((rows[root].marks.iter().map(|e| e.rate).sum::<f64>() - 10.).abs() < 1e-12);
                for e in &rows[root].marks {
                    let target = graph.representatives.nodes[e.target].state();
                    assert!(target.print_exit);
                    if !target.resolved_exit {
                        assert!(tail > 0. && (e.rate - 10. * tail).abs() < 1e-12);
                        continue;
                    }
                    assert_eq!(target.core.inventory.abs(), i64::from(ahead == 0));
                }
            }
            let cut = Cut::build(&graph, &inputs, None, &mut work).unwrap();
            assert!(cut.read(&baseline[0], now + 1).is_err());
            assert!(Cut::build(&graph, &inputs, None, &mut 0usize).is_err());
            let unsupported = ReleaseInputs {
                rolling: false,
                ..inputs
            };
            assert!(
                matches!(Cut::build(&graph,&unsupported,None,&mut work),Err(e) if e.starts_with("Unknown: unsupported opening calendar"))
            );
            let score = |cut: Cut| {
                let read = |stage: &Staged| cut.read(stage, now);
                let candidate = &candidates[0][0];
                let a = score_read(candidate, read(candidate)).unwrap();
                let b = score_read(&baseline[0], read(&baseline[0])).unwrap();
                let (v, e) = advantage(&a, &b).unwrap();
                score_interval(v, e).unwrap().scale(100.).unwrap()
            };
            // Only the analytic witness has zero continuation. Also run
            // real residual certificates; never claim they settle inventory.
            let oracle = solve(rows, &vec![0.; rows.len()], 0.1);
            let response = score(Cut {
                values: oracle,
                representatives: cut.representatives.clone(),
                wealth,
                scope: Arc::new(()),
                at: now,
                readable: cut.readable,
            });
            (response, score(cut))
        })
    }

    #[test]
    fn unresolved_geometric_tail_does_not_dilute_the_channel_contrast() {
        let mut bounds = Vec::new();
        for good in [9., 1.] {
            let (known, full) = through_generator(good, 0, 0, 0.125);
            let expected =
                -(-1_f64).exp_m1() * (good * 100. * 0.01_f64.ln_1p() - (10. - good) * 1.005) / 10.;
            assert!(known.contains(expected * 0.875) && known.width() < 1e-10);
            assert!(full.width() > known.width());
            bounds.push(full);
        }
        assert_ne!(bounds[0], bounds[1]);
    }

    #[test]
    fn condition_to_fifo_to_net_cash_to_keep() {
        for good in [9., 1.] {
            for (ahead, fee) in [(0, 0), (1, 0), (0, 10000)] {
                let (result, full) = through_generator(good, ahead, fee, 0.);
                eprintln!("including open inventory: {full:?}");
                assert!(full.lower <= result.lower && full.upper >= result.upper);
                let u = |x: f64| {
                    if x >= 0. {
                        100. * (x / 100.).ln_1p()
                    } else {
                        x - x * x / 200.
                    }
                };
                let r = fee as f64 / crate::contracts::FEE_RATE_DENOMINATOR as f64;
                let exact = if ahead > 0 {
                    0.
                } else {
                    -(-1_f64).exp_m1()
                        * (good * u(1. - 102. * r) + (10. - good) * u(-1. - 100. * r))
                        / 10.
                };
                eprintln!(
                    "channel test good={good} ahead={ahead} fee={fee} score={result:?} oracle={exact}"
                );
                assert!(result.contains(exact) && result.width() < 1e-10);
            }
        }
    }

    #[test]
    fn equal_hawkes_totals_preserve_opposite_advantage_through_keep() {
        for good in [9., 1.] {
            let bad = 10. - good;
            let rows = [
                row(&[(2, good, 1.), (3, bad, -1.)]),
                row(&[]),
                row(&[]),
                row(&[]),
            ];
            let result = paired(&solve(&rows, &[0.; 4], 0.1));
            let exact = -(-1_f64).exp_m1() * (good * 100. * 0.01_f64.ln_1p() - bad * 1.005) / 10.;
            eprintln!(
                "good={good} bad={bad} advantage=[{:.12}, {:.12}] oracle={exact:.12}",
                result.lower, result.upper
            );
            assert!(result.contains(exact) && result.width() < 1e-11);
            assert_eq!(result.lower > 0., good > 5.);
            assert_eq!(result.upper < 0., good < 5.);
            // Different cash, identical terminal: aggregation must retain
            // the signed first moment and both signs of the witness.
            let merged = [row(&[(2, good, 1.), (2, bad, -1.)]), row(&[]), row(&[])];
            let bound = paired(&solve(&merged, &[0.; 3], 0.1));
            assert!(bound.contains(exact));
            assert_eq!(bound.lower > 0., good > 5.);
            assert_eq!(bound.upper < 0., good < 5.);
        }
    }

    #[test]
    fn silent_post_clock_and_no_event_continuation_are_not_free() {
        // Exponential Post acceptance followed by a print, both rate 10.
        // If no print follows the acceptance, a remaining liability costs 1.
        let rows = [
            row(&[(2, 10., 0.)]),
            row(&[]),
            row(&[(3, 10., 2.)]),
            row(&[]),
        ];
        for t in [0., 0.001, 0.1, 1., 100.] {
            let result = paired(&solve(&rows, &[0., 0., -1., -1.], t));
            let p0 = (-10. * t).exp();
            let p1 = p0 * 10. * t;
            let exact = 100. * 0.01_f64.ln_1p() * (1. - p0 - p1) - 1.005 * p1;
            assert!(
                result.contains(exact) && result.width() < 1e-9,
                "{t}: {result:?} vs {exact}"
            );
        }
    }

    #[test]
    fn unresolved_event_keeps_its_own_rate_and_liability() {
        let rows = [
            row(&[(2, 9., 1.), (3, 1., 0.)]),
            row(&[]),
            row(&[]),
            row(&[]),
        ];
        let mut ends = [Cash::deterministic(zero()).unwrap(); 4];
        ends[3] = Cash {
            mean: I::new(-20., 20.).unwrap(),
            second: I::new(0., 400.).unwrap(),
        };
        let bound = paired(
            &evaluate(
                &rows,
                &ends.map(Some),
                I::point(100.),
                I::point(0.1),
                &mut 10000usize,
            )
            .unwrap(),
        );
        for payoff in [-22., 100. * 0.2_f64.ln_1p()] {
            assert!(
                bound.contains(-(-1_f64).exp_m1() * (9. * 100. * 0.01_f64.ln_1p() + payoff) / 10.)
            );
        }
        assert!(bound.lower < 0. && bound.upper > 0.);
    }

    #[test]
    fn paid_internal_transition_is_rejected() {
        let rows = [row(&[(1, 1., 1.)]), row(&[(2, 1., -1.)]), row(&[])];
        assert!(
            evaluate(
                &rows,
                &[Some(Cash::deterministic(zero()).unwrap()); 3],
                I::point(100.),
                I::point(0.1),
                &mut 1000usize
            )
            .is_err()
        );
    }
}
