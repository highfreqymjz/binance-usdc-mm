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
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, time::Duration};
use trading_types::{Result, rules::LimitRules};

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
pub struct Domain {
    pub rules: LimitRules,
    pub command_id_start: u64,
    pub slots: Vec<Slot>,
}
impl Domain {
    pub fn axes(&self) -> Result<Vec<IntegerAxis>> {
        self.rules.validate()?;
        if self.slots.is_empty() {
            return Err("empty action domain".into());
        }
        let mut ids = BTreeSet::new();
        let mut existing = BTreeSet::new();
        let mut axes = Vec::new();
        for s in &self.slots {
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
    pub paired_holdout: control::PairedEvaluation,
    pub candidate_paired_holdout: Option<control::PairedEvaluation>,
    pub retained_incumbent: bool,
    pub rejected_constraints: u64,
    pub next_lot_values: Vec<Option<f64>>,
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
pub fn solve(
    model: &HiddenModel,
    belief: &Belief,
    request: &Request,
    budget: &Budget,
) -> Result<Proposal> {
    if request.search_seeds.len() < 2
        || request.holdout_seeds.len() < 2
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
    let mut rejected = 0;
    let search = control::anytime_search(
        &axes,
        &request.warm,
        request.maximum_evaluations,
        Duration::from_millis(request.deadline_millis),
        |point| {
            let Some(plan) = request.domain.compile(point)? else {
                return Ok(None);
            };
            match evaluate(&plan, &request.search_seeds) {
                Ok(e)
                    if e.worst_parameter_es
                        <= request.simulation.constraints.remaining_tail_budget =>
                {
                    let difference = control::evaluate_difference(
                        model,
                        belief,
                        &plan,
                        &incumbent,
                        &request.simulation,
                        &request.search_seeds,
                        || request.continuation.policy(),
                        request.standard_error_multiple,
                        budget,
                    )?;
                    Ok(Some(difference.robust_lower_difference))
                }
                Ok(_) => {
                    rejected += 1;
                    Ok(None)
                }
                Err(e) if constraint_failure(&e) => {
                    rejected += 1;
                    Ok(None)
                }
                Err(e) => Err(e),
            }
        },
    )?;
    let selected = request
        .domain
        .compile(&search.point)?
        .ok_or("search returned illegal action")?;
    let incumbent_holdout = evaluate(&incumbent, &request.holdout_seeds)?;
    if incumbent_holdout.worst_parameter_es > request.simulation.constraints.remaining_tail_budget {
        return Err("incumbent failed independent risk evaluation".into());
    }
    let candidate = evaluate(&selected, &request.holdout_seeds);
    let mut candidate_paired_holdout = None;
    let (holdout, retained_incumbent) = match candidate {
        Ok(e) if e.worst_parameter_es <= request.simulation.constraints.remaining_tail_budget => {
            let paired = control::evaluate_difference(
                model,
                belief,
                &selected,
                &incumbent,
                &request.simulation,
                &request.holdout_seeds,
                || request.continuation.policy(),
                request.standard_error_multiple,
                budget,
            )?;
            let improves = paired.robust_lower_difference > 0.0;
            candidate_paired_holdout = Some(paired);
            if improves {
                (e, false)
            } else {
                (incumbent_holdout.clone(), true)
            }
        }
        Ok(_) => (incumbent_holdout.clone(), true),
        Err(e) if constraint_failure(&e) => (incumbent_holdout.clone(), true),
        Err(e) => return Err(e),
    };
    let paired_holdout = if retained_incumbent {
        control::PairedEvaluation {
            mean: 0.0,
            standard_error: 0.0,
            robust_lower_difference: 0.0,
            parameter_differences: belief
                .hypotheses
                .iter()
                .map(|h| {
                    (
                        h.parameter,
                        super::decision::Estimate {
                            mean: 0.0,
                            standard_error: 0.0,
                            samples: request.holdout_seeds.len(),
                        },
                    )
                })
                .collect(),
        }
    } else {
        candidate_paired_holdout
            .clone()
            .ok_or("missing paired holdout")?
    };
    let point = if retained_incumbent {
        &request.warm
    } else {
        &search.point
    };
    let plan = if retained_incumbent {
        incumbent
    } else {
        selected
    };
    let mut next_lot_values = Vec::new();
    for i in 0..request.domain.slots.len() {
        let index = 3 * i + 2;
        let mut adjacent = point.clone();
        let value = if adjacent[index] < axes[index].upper {
            adjacent[index] += 1;
            if let Some(p) = request.domain.compile(&adjacent)? {
                match evaluate(&p, &request.holdout_seeds) {
                    Ok(v) => Some(v.mean - holdout.mean),
                    Err(e) if constraint_failure(&e) => None,
                    Err(e) => return Err(e),
                }
            } else {
                None
            }
        } else {
            None
        };
        next_lot_values.push(value);
    }
    Ok(Proposal {
        dependencies: request.dependencies.clone(),
        expires_at: request.expires_at,
        plan,
        search,
        holdout,
        incumbent_holdout,
        paired_holdout,
        candidate_paired_holdout,
        retained_incumbent,
        rejected_constraints: rejected,
        next_lot_values,
    })
}
