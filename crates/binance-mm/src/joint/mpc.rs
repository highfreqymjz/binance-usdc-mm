//! Integer action-domain compiler and end-to-end stochastic MPC. The resulting
//! proposal must still be re-certified by the independent execution/safety writer.
use super::{
    Budget,
    control::{
        self, Action, Command, Decision, Delivered, Evaluation, IntegerAxis, Plan, Policy,
        SearchResult, Simulation,
    },
    inference::{Belief, HiddenModel},
    market::OrderKey,
};
use binance_protocol::{Result, rules::LimitRules};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Slot {
    pub side: i8,
    pub existing: Option<OrderKey>,
    pub replacement_id: u64,
    pub minimum_price_tick: i64,
    pub maximum_price_tick: i64,
    pub maximum_lots: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reduction {
    pub side: i8,
    pub minimum_price_tick: i64,
    pub maximum_price_tick: i64,
    pub maximum_lots: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Domain {
    pub rules: LimitRules,
    pub command_id_start: u64,
    pub slots: Vec<Slot>,
    #[serde(default)]
    pub reduction: Option<Reduction>,
}
impl Domain {
    pub fn axes(&self) -> Result<Vec<IntegerAxis>> {
        self.rules.validate()?;
        let mut ids = BTreeSet::new();
        let mut existing = BTreeSet::new();
        let mut axes = Vec::new();
        for s in &self.slots {
            super::compute::checkpoint()?;
            if ![-1, 1].contains(&s.side)
                || s.minimum_price_tick <= 0
                || s.maximum_price_tick < s.minimum_price_tick
                || s.maximum_lots <= 0
                || !ids.insert(s.replacement_id)
                || s.existing
                    .as_ref()
                    .is_some_and(|k| !existing.insert(k.clone()))
            {
                return Err("invalid action slot/support".into());
            }
            axes.extend([
                IntegerAxis {
                    lower: 0,
                    upper: if s.existing.is_some() { 4 } else { 1 },
                },
                IntegerAxis {
                    lower: s.minimum_price_tick,
                    upper: s.maximum_price_tick,
                },
                IntegerAxis {
                    lower: 0,
                    upper: s.maximum_lots,
                },
            ]);
        }
        if let Some(r) = &self.reduction {
            if ![-1, 1].contains(&r.side)
                || r.maximum_lots <= 0
                || r.minimum_price_tick <= 0
                || r.maximum_price_tick < r.minimum_price_tick
            {
                return Err("invalid reduce action domain".into());
            }
            axes.extend([
                IntegerAxis { lower: 0, upper: 2 },
                IntegerAxis {
                    lower: r.minimum_price_tick,
                    upper: r.maximum_price_tick,
                },
                IntegerAxis {
                    lower: 0,
                    upper: r.maximum_lots,
                },
            ]);
        }
        if existing.iter().any(|k| ids.contains(&k.id)) {
            return Err("replacement must use a distinct order identity".into());
        }
        Ok(axes)
    }
    /// Slot mode: keep/absent, cancel/post, native amend, serial replace, overlap
    /// replace. All integer prices and quantities in the declared domain remain
    /// searchable, including non-concave and jointly beneficial combinations.
    pub fn compile(&self, point: &[i64]) -> Result<Option<Plan>> {
        let axes = self.axes()?;
        if point.len() != axes.len()
            || point
                .iter()
                .zip(&axes)
                .any(|(x, a)| *x < a.lower || *x > a.upper)
        {
            return Err("candidate outside declared integer domain".into());
        }
        let mut commands = Vec::new();
        for (i, s) in self.slots.iter().enumerate() {
            super::compute::checkpoint()?;
            let (mode, price, lots) = (point[3 * i], point[3 * i + 1], point[3 * i + 2]);
            if mode == 0 {
                continue;
            }
            let command_id = self
                .command_id_start
                .checked_add((i as u64).checked_mul(2).ok_or("command id overflow")?)
                .ok_or("command id overflow")?;
            if mode == 1 && s.existing.is_some() {
                commands.push(Command {
                    id: command_id,
                    after_ack: vec![],
                    action: Action::Cancel {
                        key: s.existing.clone().ok_or("missing existing order")?,
                    },
                });
                continue;
            }
            let price_atoms = price
                .checked_mul(self.rules.units.tick)
                .ok_or("price conversion overflow")?;
            let quantity_atoms = lots
                .checked_mul(self.rules.units.lot)
                .ok_or("quantity conversion overflow")?;
            if self
                .rules
                .check(price_atoms, quantity_atoms, false)
                .is_err()
            {
                return Ok(None);
            }
            let post = Action::Post {
                key: OrderKey {
                    id: s.replacement_id,
                    generation: 0,
                },
                side: s.side,
                price,
                lots,
            };
            match (&s.existing, mode) {
                (None, 1) => commands.push(Command {
                    id: command_id,
                    after_ack: vec![],
                    action: post,
                }),
                (Some(key), 2) => commands.push(Command {
                    id: command_id,
                    after_ack: vec![],
                    action: Action::Amend {
                        key: key.clone(),
                        new_generation: key
                            .generation
                            .checked_add(1)
                            .ok_or("generation overflow")?,
                        price,
                        total_lots: lots,
                    },
                }),
                (Some(key), 3 | 4) => {
                    let next = command_id.checked_add(1).ok_or("command id overflow")?;
                    if mode == 3 {
                        commands.push(Command {
                            id: command_id,
                            after_ack: vec![],
                            action: Action::Cancel { key: key.clone() },
                        });
                        commands.push(Command {
                            id: next,
                            after_ack: vec![command_id],
                            action: post,
                        });
                    } else {
                        commands.push(Command {
                            id: command_id,
                            after_ack: vec![],
                            action: post,
                        });
                        commands.push(Command {
                            id: next,
                            after_ack: vec![],
                            action: Action::Cancel { key: key.clone() },
                        });
                    }
                }
                _ => return Ok(None),
            }
        }
        if let Some(r) = &self.reduction {
            let index = 3 * self.slots.len();
            let (mode, price, lots) = (point[index], point[index + 1], point[index + 2]);
            if mode != 0 {
                let quantity = lots
                    .checked_mul(self.rules.units.lot)
                    .ok_or("reduce quantity overflow")?;
                let atoms = price
                    .checked_mul(self.rules.units.tick)
                    .ok_or("reduce price overflow")?;
                if self.rules.check(atoms, quantity, true).is_err() {
                    return Ok(None);
                }
                let id = self
                    .command_id_start
                    .checked_add(
                        (self.slots.len() as u64)
                            .checked_mul(2)
                            .ok_or("reduce command id overflow")?,
                    )
                    .ok_or("reduce command id overflow")?;
                commands.push(Command {
                    id,
                    after_ack: vec![],
                    action: Action::Reduce {
                        side: r.side,
                        lots,
                        limit: if mode == 1 { None } else { Some(price) },
                    },
                });
            }
        }
        let plan = Plan { commands };
        plan.validate()?;
        Ok(Some(plan))
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyCell {
    pub minimum_inventory: i64,
    pub maximum_inventory: i64,
    pub minimum_reference: f64,
    pub maximum_reference: f64,
    pub decision: Plan,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyStage {
    pub cells: Vec<PolicyCell>,
    pub next_review: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Continuation {
    pub stages: Vec<PolicyStage>,
}
struct TablePolicy {
    stages: Vec<PolicyStage>,
    cursor: usize,
}
impl Policy for TablePolicy {
    fn decide(&mut self, s: &Delivered) -> Result<Decision> {
        let Some(stage) = self.stages.get(self.cursor) else {
            return Ok(Decision {
                plan: Plan::default(),
                next_review: None,
            });
        };
        let mut matches = stage.cells.iter().filter(|c| {
            s.inventory >= c.minimum_inventory
                && s.inventory <= c.maximum_inventory
                && s.reference >= c.minimum_reference
                && s.reference <= c.maximum_reference
        });
        let cell = matches
            .next()
            .ok_or("continuation policy outside declared support")?;
        if matches.next().is_some() {
            return Err("ambiguous continuation policy cells".into());
        }
        self.cursor += 1;
        Ok(Decision {
            plan: cell.decision.clone(),
            next_review: stage.next_review,
        })
    }
}
impl Continuation {
    pub fn policy(&self) -> Box<dyn Policy> {
        Box::new(TablePolicy {
            stages: self.stages.clone(),
            cursor: 0,
        })
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Dependencies {
    pub book: u64,
    pub private: u64,
    pub account: u64,
    pub rules: u64,
    pub model: u64,
    pub mandate: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub dependencies: Dependencies,
    pub expires_at: f64,
    pub domain: Domain,
    pub warm: Vec<i64>,
    pub simulation: Simulation,
    pub continuation: Continuation,
    pub search_seeds: Vec<u64>,
    pub holdout_seeds: Vec<u64>,
    pub maximum_evaluations: u64,
    pub deadline_millis: u64,
    /// Required lower confidence margin is an externally chosen decision precision.
    pub standard_error_multiple: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proposal {
    pub dependencies: Dependencies,
    pub expires_at: f64,
    pub plan: Plan,
    pub search: SearchResult,
    pub holdout: Evaluation,
    pub incumbent_holdout: Evaluation,
    pub retained_incumbent: bool,
    pub rejected_constraints: u64,
    pub next_lot_values: Vec<Option<f64>>,
    pub selected_point: Vec<i64>,
    pub horizon: f64,
    pub continuation_end: f64,
    pub stop_reason: Option<String>,
}
impl Proposal {
    pub fn check_versions(&self, current: &Dependencies, now: f64) -> Result<()> {
        if !now.is_finite() || now > self.expires_at || current != &self.dependencies {
            return Err("expired/stale model proposal".into());
        }
        self.plan.validate()
    }
}
fn constraint_failure(error: &str) -> bool {
    matches!(
        error,
        "reachable prefix exceeds exposure/order constraint"
            | "simulated prefix violates isolated margin/exit requirement"
            | "request capacity exceeded on execution prefix"
    )
}
/// Paired uncertainty under common random events, with the posterior mixture
/// already integrated within each seed. It does not treat particles as iid.
pub fn paired_improvement(candidate: &Evaluation, baseline: &Evaluation) -> Result<(f64, f64)> {
    if candidate.seed_values.len() < 2 || candidate.seed_values.len() != baseline.seed_values.len()
    {
        return Err("paired evaluation seed dimensions".into());
    }
    let xs: Vec<f64> = candidate
        .seed_values
        .iter()
        .zip(&baseline.seed_values)
        .map(|(a, b)| a - b)
        .collect();
    if xs.iter().any(|v| !v.is_finite()) {
        return Err("paired evaluation overflow".into());
    }
    let n = xs.len() as f64;
    let mean = xs.iter().sum::<f64>() / n;
    Ok((
        mean,
        (xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / ((n - 1.0) * n)).sqrt(),
    ))
}
pub fn solve(
    model: &HiddenModel,
    belief: &Belief,
    request: &Request,
    budget: &Budget,
) -> Result<Proposal> {
    let work = super::compute::Work::new(
        Some(Duration::from_millis(request.deadline_millis)),
        u64::MAX,
    )?;
    work.run(|| solve_bounded(model, belief, request, budget, &work))
}
fn solve_bounded(
    model: &HiddenModel,
    belief: &Belief,
    request: &Request,
    budget: &Budget,
    work: &super::compute::Work,
) -> Result<Proposal> {
    if request.search_seeds.len() < 2
        || request.holdout_seeds.len() < 2
        || request.maximum_evaluations == 0
        || request.deadline_millis == 0
        || request
            .search_seeds
            .iter()
            .any(|s| request.holdout_seeds.contains(s))
        || !request.expires_at.is_finite()
        || request.expires_at <= belief.available_at
        || request.dependencies.rules != request.domain.rules.version
        || !request.standard_error_multiple.is_finite()
        || request.standard_error_multiple < 0.0
    {
        return Err("invalid MPC evaluation/version contract".into());
    }
    let axes = request.domain.axes()?;
    if request.warm.len() != axes.len() {
        return Err("invalid warm domain dimensions".into());
    }
    let incumbent = request
        .domain
        .compile(&request.warm)?
        .ok_or("illegal warm incumbent")?;
    let evaluate = |plan: &Plan, seeds: &[u64]| {
        control::evaluate(
            model,
            belief,
            plan,
            &request.simulation,
            seeds,
            || request.continuation.policy(),
            budget,
        )
    };
    // Establish a fully evaluated safe incumbent before exploration. If this is
    // interrupted, no new model proposal exists; the execution kernel keeps its
    // previously certified plan or performs its independent risk-reducing action.
    let calibration_start = Instant::now();
    let warm_search = evaluate(&incumbent, &request.search_seeds)?;
    let incumbent_holdout = evaluate(&incumbent, &request.holdout_seeds)?;
    if warm_search.worst_parameter_es > request.simulation.constraints.remaining_tail_budget
        || incumbent_holdout.worst_parameter_es
            > request.simulation.constraints.remaining_tail_budget
    {
        return Err("incumbent failed independent risk evaluation".into());
    }
    let reserve = calibration_start.elapsed();
    let search_duration = work
        .remaining_time()
        .unwrap_or(Duration::MAX)
        .saturating_sub(reserve);
    let phase = super::compute::Work::new(Some(search_duration), u64::MAX)?;
    let mut search = SearchResult {
        point: request.warm.clone(),
        value: warm_search.mean,
        evaluated: 1,
        complete: false,
        search_gap: None,
        next_unsearched: None,
    };
    let mut point: Vec<i64> = axes.iter().map(|a| a.lower).collect();
    let mut rejected = 0;
    let mut stop_reason = None;
    let exploration = phase.run(|| {
        loop {
            if point != request.warm {
                if search.evaluated >= request.maximum_evaluations {
                    stop_reason = Some("search evaluation budget reached".into());
                    search.next_unsearched = Some(point.clone());
                    break;
                }
                super::compute::checkpoint()?;
                if let Some(plan) = request.domain.compile(&point)? {
                    match evaluate(&plan, &request.search_seeds) {
                        Ok(e)
                            if e.worst_parameter_es
                                <= request.simulation.constraints.remaining_tail_budget =>
                        {
                            if e.mean > search.value {
                                search.value = e.mean;
                                search.point = point.clone();
                            }
                        }
                        Ok(_) => rejected += 1,
                        Err(e) if constraint_failure(&e) => rejected += 1,
                        Err(e) => return Err(e),
                    }
                }
                search.evaluated += 1;
            }
            let mut changed = false;
            for i in (0..point.len()).rev() {
                super::compute::checkpoint()?;
                if point[i] < axes[i].upper {
                    point[i] = point[i].checked_add(1).ok_or("search domain overflow")?;
                    for j in i + 1..point.len() {
                        point[j] = axes[j].lower;
                    }
                    changed = true;
                    break;
                }
            }
            if !changed {
                search.complete = true;
                search.search_gap = Some(0.0);
                break;
            }
        }
        Ok(())
    });
    if let Err(e) = exploration {
        if super::compute::is_stop(&e) {
            stop_reason = Some(e);
            search.next_unsearched = Some(point);
        } else {
            return Err(e);
        }
    }
    let mut plan = incumbent;
    let mut selected_point = request.warm.clone();
    let mut holdout = incumbent_holdout.clone();
    let mut retained_incumbent = true;
    if search.point != request.warm {
        let candidate = (|| -> Result<(Plan, Evaluation)> {
            let selected = request
                .domain
                .compile(&search.point)?
                .ok_or("search returned illegal action")?;
            let evaluation = evaluate(&selected, &request.holdout_seeds)?;
            Ok((selected, evaluation))
        })();
        match candidate {
            Ok((selected, e))
                if e.worst_parameter_es <= request.simulation.constraints.remaining_tail_budget =>
            {
                let (delta, error) = paired_improvement(&e, &incumbent_holdout)?;
                if delta > request.standard_error_multiple * error {
                    plan = selected;
                    selected_point = search.point.clone();
                    holdout = e;
                    retained_incumbent = false;
                }
            }
            Ok(_) => {}
            Err(e) if constraint_failure(&e) => {}
            Err(e) if super::compute::is_stop(&e) => stop_reason = Some(e),
            Err(e) => return Err(e),
        }
    }
    let mut next_lot_values =
        vec![None; request.domain.slots.len() + usize::from(request.domain.reduction.is_some())];
    for (i, value) in next_lot_values.iter_mut().enumerate() {
        let index = 3 * i + 2;
        let mut adjacent = selected_point.clone();
        if adjacent[index] < axes[index].upper {
            adjacent[index] += 1;
            let diagnostic = (|| -> Result<Option<f64>> {
                if let Some(p) = request.domain.compile(&adjacent)? {
                    let e = evaluate(&p, &request.holdout_seeds)?;
                    Ok(Some(e.mean - holdout.mean))
                } else {
                    Ok(None)
                }
            })();
            match diagnostic {
                Ok(v) => *value = v,
                Err(e) if constraint_failure(&e) => {}
                Err(e) if super::compute::is_stop(&e) => {
                    stop_reason = Some(e);
                    break;
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(Proposal {
        dependencies: request.dependencies.clone(),
        expires_at: request.expires_at,
        plan,
        search,
        holdout,
        incumbent_holdout,
        retained_incumbent,
        rejected_constraints: rejected,
        next_lot_values,
        selected_point,
        horizon: request.simulation.horizon,
        continuation_end: request.simulation.continuation_end,
        stop_reason,
    })
}
