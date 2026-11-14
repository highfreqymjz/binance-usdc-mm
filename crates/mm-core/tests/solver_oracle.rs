//! Acceptance T06: the production QVI solver against independent reference
//! solutions of three small finite problems.
//!
//! Each problem is stated once in plain parameters (the `oracle` structs)
//! and posed twice: as a production `compile::Program` (compiled by
//! `Program::compile`, given its error budget by `compile::estimate_errors`,
//! the function `Program::compile_release` calls, and decided by
//! `ValueFunction::decide`, the call `qvi_runtime::Artifact::propose` makes,
//! with the release's baseline, review bound and paired error bound), and to
//! the reference solvers in `oracle/`, which import nothing from `mm_core`.
//! Nothing is injected: the production value, error budget and decisions are
//! whatever the production path computes.
//!
//! `compile_release` itself is not called because it refuses any model with
//! interventions unless a parametric execution catalog names its modes
//! (problem b); the catalog changes mode names and plan instantiation, not
//! the solve or the error estimate.
//!
//! Compared, per problem:
//! - value: max |V̂ − V| over every released slice time and every mesh node
//!   and mesh midpoint, against the sum B_num of the four error terms the
//!   release computes (interpolation + time_discretization +
//!   state_truncation + online_step). The five declared terms (statistical, structural,
//!   action_restriction, belief_compression, event_tail) are zero by
//!   construction here (the reference uses exactly the production law,
//!   action set and belief) and are declared at 1e-12 only because the type
//!   refuses a declared zero; they are not counted in B_num.
//! - action ranking: at check states, the decision of `decide` against the
//!   reference's exact value of each candidate over the same decision step
//!   d (= `next_review − time` reported by `decide`): hold the action for d
//!   or until the first event, then act optimally; an intervention is its
//!   reward plus the optimal value after it. Where the reference gap between
//!   the best and the second-best candidate exceeds 2B (B = full release
//!   budget), the decision must be the reference's best. Where the best
//!   candidate adds risk the gate admits it only when its estimated
//!   advantage over the release's no-new-risk value Ŵ (the problem solved
//!   without risk-increasing actions) exceeds B + B_W (B_W the budget of
//!   Ŵ), which is guaranteed only when the reference advantage over the
//!   reference W exceeds 2(B + B_W); such states qualify only then.
//! - regret: the production decision policy (decided at review times,
//!   re-decided on every state change) evaluated under the reference model,
//!   against the reference optimum; asserted within the paired bound 2B.
//! - the value `decide` reports for its choice against the reference value
//!   of that choice; asserted within B (the budget bounds one action value).
//!
//! Synthetic parameters only: none is fitted to a market and no number here
//! is evidence about profit.
mod oracle;
mod support;

use mm_core::joint::{
    belief_qvi::{Affine, FlowSpec, InterventionSpec, MarkedObservation, Reset},
    compile::{
        DeclaredBound, ErrorEstimation, Estimate, ModeSpec, Program, estimate_release_errors,
    },
    control::{Action, Command, Plan},
    identity::Identity,
    market::OrderKey,
    qvi::{self, Choice, Domain, ErrorBudget, Options, State},
    qvi_runtime::{Artifact, Binding, Feature, FeatureObservation},
};
use oracle::{
    Act, Belief, BeliefAction, BeliefEvent, BeliefSolution, Finite, FiniteSolution, Hold, Impulse,
    Jump,
};

/// Declared (non-computable) terms: zero by construction, see module doc.
const DECLARED: f64 = 1e-12;

fn identity() -> Identity {
    Identity {
        venue: "synthetic".into(),
        account: "t06-reference".into(),
        instrument: "reference-problem".into(),
        settlement_currency: "USDC".into(),
        rules_version: 1,
        model_version: 1,
        mandate_version: 1,
    }
}
fn constant(v: f64, dimension: usize) -> Affine {
    Affine {
        intercept: v,
        coefficients: vec![0.0; dimension],
        nonlinear: vec![],
    }
}
fn matrix(values: &[Vec<f64>], dimension: usize) -> Vec<Vec<Affine>> {
    values
        .iter()
        .map(|row| row.iter().map(|v| constant(*v, dimension)).collect())
        .collect()
}
fn reset(mode: usize, dimension: usize) -> Reset {
    Reset {
        couplings: vec![],
        mode,
        scale: vec![1.0; dimension],
        shift: vec![0.0; dimension],
    }
}
fn options(horizon: f64, dt: f64) -> Options {
    Options {
        start: 0.0,
        end: horizon,
        time_step: dt,
        maximum_steps: 10_000_000,
        maximum_actions: 64,
        maximum_branches: 64,
        cfl: 0.5,
    }
}
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

/// The production artifact with the release error budget attached.
struct Released {
    artifact: Artifact,
    budget: ErrorBudget,
    /// interpolation + time_discretization + state_truncation + online_step.
    numerical: f64,
    /// Every term (B_V, the bound of one candidate value in the gate).
    total: f64,
    /// Every term of the no-new-risk value's budget (B_W); 0 without one.
    restricted_total: f64,
}
fn release(program: &Program) -> Released {
    release_declaring(program, DECLARED)
}
/// `release` with every declared (non-computable) term at `money`.
fn release_declaring(program: &Program, money: f64) -> Released {
    let mut artifact = program.compile().unwrap().artifact;
    let evidence = sha256_hex(include_str!("oracle/mod.rs").as_bytes());
    let declared = || DeclaredBound {
        money,
        evidence_sha256: evidence.clone(),
        description: "zero by construction in a reference comparison (same law, actions \
                      and belief as the reference); the type refuses a declared zero"
            .into(),
    };
    estimate_release_errors(
        &mut artifact,
        &program.numerical,
        &ErrorEstimation {
            maximum_nodes: 1 << 22,
            action_restriction: Estimate::Declared(declared()),
            belief_compression: Estimate::Declared(declared()),
            statistical: Estimate::Declared(declared()),
            structural: Estimate::Declared(declared()),
            event_tail: Estimate::Declared(declared()),
            residual_reviews: None,
            identification: None,
        },
    )
    .unwrap();
    artifact.validate().unwrap();
    let budget = artifact.value.error.clone();
    let restricted_total = artifact
        .restricted_value
        .as_ref()
        .map_or(0.0, |w| w.error.total().unwrap());
    let money = |t: &Option<qvi::ErrorTerm>| t.as_ref().unwrap().money;
    let numerical = money(&budget.interpolation)
        + money(&budget.time_discretization)
        + money(&budget.state_truncation)
        + money(&budget.online_step);
    let total = budget.total().unwrap();
    Released {
        artifact,
        budget,
        numerical,
        total,
        restricted_total,
    }
}
fn adds_risk(artifact: &Artifact, mode: usize, id: &str) -> bool {
    artifact
        .model
        .plan(mode, id)
        .unwrap()
        .commands
        .iter()
        .any(|c| matches!(c.action, Action::Post { .. } | Action::Amend { .. }))
}
/// The runtime decision: `decide` with the release's gate, as `propose`.
fn decide(r: &Released, t: f64, state: &State) -> qvi::Decision {
    let a = &r.artifact;
    let mode = state.mode;
    let increases_risk = |id: &str| -> mm_core::Result<bool> { Ok(adds_risk(a, mode, id)) };
    a.value
        .decide(
            &a.model,
            t,
            state,
            a.maximum_review_seconds,
            &a.gate(&increases_risk),
        )
        .unwrap()
}
/// The decision of the released restricted value Ŵ alone, with no new
/// risk admitted: the gate's no-new-risk fallback. `None` without a
/// restricted value or where it has no support.
fn restricted_decision(r: &Released, t: f64, state: &State) -> Option<qvi::Decision> {
    let a = &r.artifact;
    let w = a.restricted_value.as_ref()?;
    let mode = state.mode;
    let increases_risk = |id: &str| -> mm_core::Result<bool> { Ok(adds_risk(a, mode, id)) };
    w.decide(
        &a.model,
        t,
        state,
        a.maximum_review_seconds,
        &qvi::Gate {
            baseline: &a.baseline_action,
            value_bound: None,
            restricted: None,
            gated: None,
            increases_risk: &increases_risk,
        },
    )
    .ok()
}
fn chosen(decision: &qvi::Decision) -> String {
    match &decision.choice {
        Choice::Wait(id) | Choice::Intervene(id) => id.clone(),
        other => panic!("reference problems have no boundary: {other:?}"),
    }
}

#[derive(Debug, Default)]
struct Ranking {
    /// States with at least two candidates.
    states: usize,
    qualifying: usize,
    disagree_qualifying: usize,
    disagree_all: usize,
    /// Reference value of the best candidate minus that of the chosen one.
    max_decision_regret: f64,
    /// |value reported by decide − reference value of the chosen candidate|.
    max_decision_value_error: f64,
    /// First qualifying disagreement, for the report.
    example: Option<String>,
}
impl Ranking {
    /// `restricted` is the reference no-new-risk value W(t, state) and
    /// `restricted_bound` its release budget B_W.
    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        what: String,
        candidates: &[(String, f64, bool)],
        reported: &[(String, f64)],
        restricted: f64,
        decision: &qvi::Decision,
        bound: f64,
        restricted_bound: f64,
    ) {
        let id = chosen(decision);
        let value_of = |name: &str| {
            candidates
                .iter()
                .find(|c| c.0 == name)
                .unwrap_or_else(|| panic!("{what}: production action {name} not in reference"))
                .1
        };
        let q_chosen = value_of(&id);
        // The reported value against the reference value of the chosen
        // candidate under the continuation `decide` used (Q_V, or Q_W in
        // the gate's no-new-risk fallback).
        let q_reported = reported
            .iter()
            .find(|c| c.0 == id)
            .unwrap_or_else(|| panic!("{what}: production action {id} not in reference"))
            .1;
        self.max_decision_value_error = self
            .max_decision_value_error
            .max((decision.value - q_reported).abs());
        if candidates.len() < 2 {
            return;
        }
        self.states += 1;
        let mut sorted: Vec<_> = candidates.to_vec();
        sorted.sort_by(|a, b| b.1.total_cmp(&a.1));
        let (best, second) = (&sorted[0], &sorted[1]);
        let gap = best.1 - second.1;
        // The gate admits a risk-increasing candidate when its estimate
        // beats the restricted estimate by B + B_W, guaranteed when the
        // reference advantage over W exceeds 2(B + B_W).
        let advantage = best.1 - restricted;
        let qualifies =
            gap > 2.0 * bound && (!best.2 || advantage > 2.0 * (bound + restricted_bound));
        let regret = best.1 - q_chosen;
        self.max_decision_regret = self.max_decision_regret.max(regret);
        let agrees = id == best.0;
        if !agrees && regret > 1e-12 {
            self.disagree_all += 1;
        }
        if qualifies {
            self.qualifying += 1;
            if !agrees {
                self.disagree_qualifying += 1;
                self.example.get_or_insert(format!(
                    "{what}: chose {id} ({q_chosen:.6}), reference best {} ({:.6}), gap {gap:.6}, 2B {:.6}",
                    best.0,
                    best.1,
                    2.0 * bound
                ));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Finite, fully observed problems (a, b).

/// The Reference price is an exogenous conditioned feature: quotes are
/// relative to it, so no value depends on its level. It gives the mesh one
/// real axis without adding interpolation error.
const REFERENCE_AXIS: [f64; 2] = [90.0, 110.0];

fn finite_program(
    problem: &Finite,
    ranks: &[u64],
    plan: &dyn Fn(&str) -> Plan,
    horizon: f64,
    dt: f64,
    review: f64,
) -> Program {
    let d = 1;
    let modes = problem.modes();
    Program {
        execution: None,
        identity: identity(),
        contract: None,
        feature_version: "t06-reference".into(),
        observation_version: "t06-reference".into(),
        calibration_version: "t06-synthetic-reference-only".into(),
        dimension: d,
        hidden_states: 1,
        modes: (0..modes)
            .map(|m| ModeSpec {
                resource_rank: ranks[m],
                flows: problem.holds[m]
                    .iter()
                    .map(|h| FlowSpec {
                        scheduled: None,
                        id: h.id.clone(),
                        plan: Plan::default(),
                        hidden_rates: matrix(&[vec![0.0]], d),
                        hidden_wealth: matrix(&[vec![0.0]], d),
                        drift: vec![constant(0.0, d)],
                        variance: vec![constant(0.0, d)],
                        wealth_rate: vec![constant(h.running, d)],
                        observations: h
                            .jumps
                            .iter()
                            .map(|j| MarkedObservation {
                                label: j.label.clone(),
                                kernel: matrix(&[vec![j.rate]], d),
                                wealth: matrix(&[vec![j.reward]], d),
                                reset: reset(j.to, d),
                            })
                            .collect(),
                    })
                    .collect(),
                interventions: problem.impulses[m]
                    .iter()
                    .map(|i| InterventionSpec {
                        id: i.id.clone(),
                        plan: plan(&i.id),
                        reset: reset(i.to, d),
                        wealth: constant(i.reward, d),
                    })
                    .collect(),
                terminal: vec![constant(problem.terminal[m], d)],
                resolved_boundary: None,
            })
            .collect(),
        risk_budgets: vec![],
        memory: vec![],
        joint_wealth: vec![],
        adverse_selection: None,
        domain: Domain {
            axes: vec![REFERENCE_AXIS.to_vec()],
            modes,
            simplex_prefix: 0,
            maximum_nodes: 1 << 20,
        },
        numerical: options(horizon, dt),
        refinement: None,
        binding: Binding {
            features: vec![Feature::Reference],
            mode_signatures: (0..modes).map(|i| format!("{i:064x}")).collect(),
            observation: vec![FeatureObservation::Conditioned],
        },
        baseline_action: "keep".into(),
        expires_ns: u64::MAX,
        maximum_review_seconds: review,
        edge_accounting: None,
        edge_taper: vec![],
        clock: None,
        edge_wealth: vec![],
    }
}
fn finite_state(mode: usize, x: f64) -> State {
    State {
        mode,
        coordinates: vec![x],
    }
}
/// max |V̂ − V| over every slice, mode, node and midpoint of the mesh.
fn finite_value_error(r: &Released, reference: &FiniteSolution) -> f64 {
    let v = &r.artifact.value;
    let mut largest: f64 = 0.0;
    for slice in &v.slices {
        for m in 0..reference.values[0].len() {
            for x in [REFERENCE_AXIS[0], 100.0, REFERENCE_AXIS[1]] {
                let value = v
                    .value(slice.time, &finite_state(m, x), &v.model_version)
                    .unwrap();
                largest = largest.max((value - reference.value(slice.time, m)).abs());
            }
        }
    }
    largest
}
/// `restricted`: the reference solution of the problem without the
/// risk-increasing actions (the gate's no-new-risk value W).
fn finite_ranking(
    r: &Released,
    problem: &Finite,
    reference: &FiniteSolution,
    restricted: &FiniteSolution,
    times: &[f64],
) -> Ranking {
    let mut ranking = Ranking::default();
    for &t in times {
        for m in 0..problem.modes() {
            let decision = decide(r, t, &finite_state(m, 100.0));
            let d = decision.next_review - t;
            // `decide` ranks with the gated continuation Û (the problem
            // with the gate's admissions): where the gate admits every
            // action that matters downstream U = V and the reported value
            // estimates Q_V; where it admits none U = W and the decision is
            // the one Ŵ itself makes with no risk admitted, recognised here
            // by identical choice and value (then compared with Q_W).
            let fallback = restricted_decision(r, t, &finite_state(m, 100.0))
                .is_some_and(|w| chosen(&w) == chosen(&decision) && w.value == decision.value);
            let continued = if fallback { restricted } else { reference };
            let reported: Vec<(String, f64)> = problem.holds[m]
                .iter()
                .map(|h| (h.id.clone(), continued.hold_value(h, m, t, d)))
                .chain(
                    problem.impulses[m]
                        .iter()
                        .map(|i| (i.id.clone(), i.reward + continued.value(t, i.to))),
                )
                .collect();
            let mut candidates: Vec<(String, f64, bool)> = problem.holds[m]
                .iter()
                .map(|h| {
                    (
                        h.id.clone(),
                        reference.hold_value(h, m, t, d),
                        adds_risk(&r.artifact, m, &h.id),
                    )
                })
                .collect();
            candidates.extend(problem.impulses[m].iter().map(|i| {
                (
                    i.id.clone(),
                    i.reward + reference.value(t, i.to),
                    adds_risk(&r.artifact, m, &i.id),
                )
            }));
            ranking.add(
                format!("t={t:.2} mode={m}"),
                &candidates,
                &reported,
                restricted.value(t, m),
                &decision,
                r.total,
                r.restricted_total,
            );
        }
    }
    ranking
}
/// The production decision policy (decided at every review time for every
/// state; a state reached between reviews is decided with that review's
/// table) evaluated under the reference model. Returns (max over states,
/// regret per state).
fn finite_regret(
    r: &Released,
    problem: &Finite,
    horizon: f64,
    steps: usize,
    optimum: &FiniteSolution,
) -> (f64, Vec<f64>) {
    let review = r.artifact.maximum_review_seconds;
    let reviews = (horizon / review).round() as usize;
    let table: Vec<Vec<Act>> = (0..reviews)
        .map(|k| {
            let t = k as f64 * review;
            (0..problem.modes())
                .map(|m| {
                    let id = chosen(&decide(r, t, &finite_state(m, 100.0)));
                    if let Some(a) = problem.holds[m].iter().position(|h| h.id == id) {
                        Act::Hold(a)
                    } else {
                        Act::Impulse(problem.impulses[m].iter().position(|i| i.id == id).unwrap())
                    }
                })
                .collect()
        })
        .collect();
    let policy = |t: f64, m: usize| {
        let k = ((t / review + 1e-9).floor() as usize).min(reviews - 1);
        table[k][m]
    };
    let value = problem.evaluate(horizon, steps, &policy);
    let regret: Vec<f64> = (0..problem.modes())
        .map(|m| optimum.value(0.0, m) - value.value(0.0, m))
        .collect();
    (regret.iter().copied().fold(0.0, f64::max), regret)
}
fn finite_reference_self_check(
    problem: &Finite,
    horizon: f64,
    steps: usize,
) -> (FiniteSolution, f64) {
    let fine = problem.solve(horizon, steps);
    let coarse = problem.solve(horizon, steps / 2);
    let mut largest: f64 = 0.0;
    for k in 0..=steps / 2 {
        let t = horizon - k as f64 * coarse.step;
        for m in 0..problem.modes() {
            largest = largest.max((fine.value(t, m) - coarse.value(t, m)).abs());
        }
    }
    (fine, largest)
}

// Problem a: one-sided ask with a depth choice, Poisson fills, linear
// inventory penalty, maker fee and a liquidation cost at the horizon.
const A_MAX_LOTS: usize = 4;
const A_HORIZON: f64 = 5.0;
const A_STEP: f64 = 0.01;
const A_REVIEW: f64 = 0.1;
const A_REFERENCE_STEPS: usize = 50_000;
fn problem_a() -> Finite {
    let (amplitude, decay) = (2.0, 0.7); // fill rate A·exp(−k·depth), per second
    let tick_value = 1.0; // money per tick·lot (synthetic)
    let maker_fee = 0.2; // money per filled lot
    let penalty = 0.3; // money per lot·second
    let liquidation = 2.5; // money per lot left at the horizon
    let holds = (0..=A_MAX_LOTS)
        .map(|q| {
            let running = -penalty * q as f64;
            let mut holds = vec![Hold {
                id: "keep".into(),
                running,
                jumps: vec![],
            }];
            if q >= 1 {
                for depth in 1..=3 {
                    holds.push(Hold {
                        id: format!("ask{depth}"),
                        running,
                        jumps: vec![Jump {
                            label: "ask_fill".into(),
                            rate: amplitude * (-decay * depth as f64).exp(),
                            to: q - 1,
                            reward: depth as f64 * tick_value - maker_fee,
                        }],
                    });
                }
            }
            holds
        })
        .collect();
    Finite {
        terminal: (0..=A_MAX_LOTS).map(|q| -liquidation * q as f64).collect(),
        holds,
        impulses: vec![vec![]; A_MAX_LOTS + 1],
    }
}
fn program_a(dt: f64) -> Program {
    finite_program(
        &problem_a(),
        &[1; A_MAX_LOTS + 1],
        &|_| Plan::default(),
        A_HORIZON,
        dt,
        A_REVIEW,
    )
}

// Problem b: two-sided one-lot quotes, inventory limit ±2, post/cancel
// interventions with costs, two same-instant request slots refilled at a
// Poisson rate (the resource rank of the intervention operator).
const B_MAX_LOTS: i64 = 2;
const B_SLOTS: usize = 2;
const B_HORIZON: f64 = 3.0;
const B_STEP: f64 = 0.01;
const B_REVIEW: f64 = 0.1;
const B_REFERENCE_STEPS: usize = 30_000;
fn b_index(q: i64, bid: usize, ask: usize, slots: usize) -> usize {
    ((((q + B_MAX_LOTS) as usize) * 2 + bid) * 2 + ask) * (B_SLOTS + 1) + slots
}
fn b_modes() -> usize {
    b_index(B_MAX_LOTS, 1, 1, B_SLOTS) + 1
}
fn problem_b() -> (Finite, Vec<u64>) {
    let fill_rate = 1.0; // per side, per second
    let half_spread = 1.0; // money per lot (one tick, synthetic)
    let maker_fee = 0.1;
    let penalty = 0.4; // money per |lot|·second
    let liquidation = 1.5; // money per |lot| at the horizon
    let post_cost = 0.05;
    let cancel_cost = 0.02;
    let refill = 4.0; // request slots per second
    let n = b_modes();
    let mut terminal = vec![0.0; n];
    let mut holds = vec![vec![]; n];
    let mut impulses = vec![vec![]; n];
    let mut ranks = vec![0; n];
    for q in -B_MAX_LOTS..=B_MAX_LOTS {
        for bid in 0..2 {
            for ask in 0..2 {
                for slots in 0..=B_SLOTS {
                    let m = b_index(q, bid, ask, slots);
                    terminal[m] = -liquidation * q.abs() as f64;
                    ranks[m] = slots as u64;
                    let mut jumps = vec![];
                    if bid == 1 && q < B_MAX_LOTS {
                        jumps.push(Jump {
                            label: "bid_fill".into(),
                            rate: fill_rate,
                            to: b_index(q + 1, 0, ask, slots),
                            reward: half_spread - maker_fee,
                        });
                    }
                    if ask == 1 && q > -B_MAX_LOTS {
                        jumps.push(Jump {
                            label: "ask_fill".into(),
                            rate: fill_rate,
                            to: b_index(q - 1, bid, 0, slots),
                            reward: half_spread - maker_fee,
                        });
                    }
                    if slots < B_SLOTS {
                        jumps.push(Jump {
                            label: "refill".into(),
                            rate: refill,
                            to: b_index(q, bid, ask, slots + 1),
                            reward: 0.0,
                        });
                    }
                    holds[m].push(Hold {
                        id: "keep".into(),
                        running: -penalty * q.abs() as f64,
                        jumps,
                    });
                    if slots >= 1 {
                        let mut add = |id: &str, to: usize, reward: f64| {
                            impulses[m].push(Impulse {
                                id: id.into(),
                                to,
                                reward,
                            })
                        };
                        if bid == 0 && q < B_MAX_LOTS {
                            add("post_bid", b_index(q, 1, ask, slots - 1), -post_cost);
                        }
                        if bid == 1 {
                            add("cancel_bid", b_index(q, 0, ask, slots - 1), -cancel_cost);
                        }
                        if ask == 0 && q > -B_MAX_LOTS {
                            add("post_ask", b_index(q, bid, 1, slots - 1), -post_cost);
                        }
                        if ask == 1 {
                            add("cancel_ask", b_index(q, bid, 0, slots - 1), -cancel_cost);
                        }
                    }
                }
            }
        }
    }
    (
        Finite {
            terminal,
            holds,
            impulses,
        },
        ranks,
    )
}
fn b_plan(id: &str) -> Plan {
    let key = |id| OrderKey { id, generation: 1 };
    let action = match id {
        "post_bid" => Action::Post {
            key: key(1),
            side: 1,
            price: 100,
            lots: 1,
        },
        "post_ask" => Action::Post {
            key: key(2),
            side: -1,
            price: 101,
            lots: 1,
        },
        "cancel_bid" => Action::Cancel { key: key(1) },
        "cancel_ask" => Action::Cancel { key: key(2) },
        other => panic!("unknown intervention {other}"),
    };
    Plan {
        commands: vec![Command {
            id: 1,
            after_ack: vec![],
            action,
        }],
    }
}
fn program_b(dt: f64, review: f64) -> Program {
    let (problem, ranks) = problem_b();
    finite_program(&problem, &ranks, &b_plan, B_HORIZON, dt, review)
}
/// `problem` without the actions the release classifies as adding risk.
fn without_risk(problem: &Finite, artifact: &Artifact) -> Finite {
    Finite {
        terminal: problem.terminal.clone(),
        holds: problem
            .holds
            .iter()
            .enumerate()
            .map(|(m, h)| {
                h.iter()
                    .filter(|h| !adds_risk(artifact, m, &h.id))
                    .cloned()
                    .collect()
            })
            .collect(),
        impulses: problem
            .impulses
            .iter()
            .enumerate()
            .map(|(m, i)| {
                i.iter()
                    .filter(|i| !adds_risk(artifact, m, &i.id))
                    .cloned()
                    .collect()
            })
            .collect(),
    }
}
/// The reference no-new-risk value of problem b (computed once).
fn b_restricted_reference() -> &'static FiniteSolution {
    static REFERENCE: std::sync::OnceLock<FiniteSolution> = std::sync::OnceLock::new();
    REFERENCE.get_or_init(|| {
        let artifact = program_b(B_STEP, B_REVIEW).compile().unwrap().artifact;
        without_risk(&problem_b().0, &artifact).solve(B_HORIZON, B_REFERENCE_STEPS)
    })
}
/// The reference of problem b and its self-refinement change (computed once).
fn b_reference() -> &'static (FiniteSolution, f64) {
    static REFERENCE: std::sync::OnceLock<(FiniteSolution, f64)> = std::sync::OnceLock::new();
    REFERENCE
        .get_or_init(|| finite_reference_self_check(&problem_b().0, B_HORIZON, B_REFERENCE_STEPS))
}

// ---------------------------------------------------------------------------
// Problem c: hidden calm/toxic regime, observed only through public price
// ticks (both actions) and own fills (only while quoting).
const C_HORIZON: f64 = 2.0;
const C_CELLS: usize = 20;
const C_STEP: f64 = 0.01;
const C_REVIEW: f64 = 0.05;
const C_REFERENCE_CELLS: usize = 2000;
const C_REFERENCE_STEPS: usize = 2000;
fn problem_c() -> Belief {
    let ticks = [1.0, 4.0]; // public price moves per second: calm, toxic
    let fills = [2.0, 3.0]; // own fills per second while quoting
    let spread = 0.5; // half-spread minus maker fee, money per fill
    let adverse = 0.6; // loss per price move while quoting
    let tick = |rewards| BeliefEvent {
        label: "tick".into(),
        rates: ticks,
        rewards,
    };
    Belief {
        switching: [0.5, 0.5],
        actions: vec![
            BeliefAction {
                id: "keep".into(),
                running: [0.0, 0.0],
                events: vec![tick([0.0, 0.0])],
            },
            BeliefAction {
                id: "quote".into(),
                running: [0.0, 0.0],
                events: vec![
                    tick([-adverse, -adverse]),
                    BeliefEvent {
                        label: "fill".into(),
                        rates: fills,
                        rewards: [spread, spread],
                    },
                ],
            },
        ],
        terminal: [0.0, 0.0],
    }
}
fn program_c(cells: usize, dt: f64) -> Program {
    let problem = problem_c();
    let d = 1;
    let diagonal = |v: [f64; 2]| matrix(&[vec![v[0], 0.0], vec![0.0, v[1]]], d);
    Program {
        execution: None,
        identity: identity(),
        contract: None,
        feature_version: "t06-reference".into(),
        observation_version: "t06-reference".into(),
        calibration_version: "t06-synthetic-reference-only".into(),
        dimension: d,
        hidden_states: 2,
        modes: vec![ModeSpec {
            resource_rank: 1,
            flows: problem
                .actions
                .iter()
                .map(|a| FlowSpec {
                    scheduled: None,
                    id: a.id.clone(),
                    plan: Plan::default(),
                    hidden_rates: matrix(
                        &[
                            vec![0.0, problem.switching[0]],
                            vec![problem.switching[1], 0.0],
                        ],
                        d,
                    ),
                    hidden_wealth: matrix(&[vec![0.0, 0.0], vec![0.0, 0.0]], d),
                    drift: vec![constant(0.0, d)],
                    variance: vec![constant(0.0, d)],
                    wealth_rate: a.running.iter().map(|v| constant(*v, d)).collect(),
                    observations: a
                        .events
                        .iter()
                        .map(|e| MarkedObservation {
                            label: e.label.clone(),
                            kernel: diagonal(e.rates),
                            wealth: diagonal(e.rewards),
                            reset: reset(0, d),
                        })
                        .collect(),
                })
                .collect(),
            interventions: vec![],
            terminal: problem.terminal.iter().map(|v| constant(*v, d)).collect(),
            resolved_boundary: None,
        }],
        risk_budgets: vec![],
        memory: vec![],
        joint_wealth: vec![],
        adverse_selection: None,
        domain: Domain {
            axes: vec![(0..=cells).map(|j| j as f64 / cells as f64).collect()],
            modes: 1,
            simplex_prefix: 1,
            maximum_nodes: 1 << 20,
        },
        numerical: options(C_HORIZON, dt),
        refinement: None,
        binding: Binding {
            features: vec![],
            mode_signatures: vec!["0".repeat(64)],
            observation: vec![],
        },
        baseline_action: "keep".into(),
        expires_ns: u64::MAX,
        maximum_review_seconds: C_REVIEW,
        edge_accounting: None,
        edge_taper: vec![],
        clock: None,
        edge_wealth: vec![],
    }
}
fn belief_state(p: f64) -> State {
    State {
        mode: 0,
        coordinates: vec![p],
    }
}
/// Mesh nodes and midpoints of the production posterior axis.
fn belief_points(cells: usize) -> Vec<f64> {
    (0..=2 * cells)
        .map(|j| j as f64 / (2 * cells) as f64)
        .collect()
}
fn belief_value_error(r: &Released, reference: &BeliefSolution, cells: usize) -> f64 {
    let v = &r.artifact.value;
    let mut largest: f64 = 0.0;
    for slice in &v.slices {
        for p in belief_points(cells) {
            let value = v
                .value(slice.time, &belief_state(p), &v.model_version)
                .unwrap();
            largest = largest.max((value - reference.value(slice.time, p)).abs());
        }
    }
    largest
}
fn belief_reference() -> &'static (BeliefSolution, f64) {
    static REFERENCE: std::sync::OnceLock<(BeliefSolution, f64)> = std::sync::OnceLock::new();
    REFERENCE.get_or_init(belief_reference_uncached)
}
fn belief_reference_uncached() -> (BeliefSolution, f64) {
    let problem = problem_c();
    let fine = problem.solve(C_HORIZON, C_REFERENCE_STEPS, C_REFERENCE_CELLS);
    let coarse = problem.solve(C_HORIZON, C_REFERENCE_STEPS / 2, C_REFERENCE_CELLS / 2);
    let mut largest: f64 = 0.0;
    for k in 0..=C_REFERENCE_STEPS / 2 {
        let t = C_HORIZON - k as f64 * coarse.step;
        for j in 0..=200 {
            let p = j as f64 / 200.0;
            largest = largest.max((fine.value(t, p) - coarse.value(t, p)).abs());
        }
    }
    (fine, largest)
}

fn report_budget(name: &str, r: &Released) {
    let money = |t: &Option<qvi::ErrorTerm>| t.as_ref().unwrap().money;
    println!(
        "{name}: budget interpolation={:.3e} time_discretization={:.3e} state_truncation={:.3e} \
         online_step={:.3e} numerical_sum={:.3e} total(with 5 declared x {DECLARED:e})={:.3e}",
        money(&r.budget.interpolation),
        money(&r.budget.time_discretization),
        money(&r.budget.state_truncation),
        money(&r.budget.online_step),
        r.numerical,
        r.total
    );
}
fn report_ranking(name: &str, ranking: &Ranking) {
    println!(
        "{name}: ranking states={} qualifying={} disagree_qualifying={} disagree_all={} \
         max_decision_regret={:.3e} max_decision_value_error={:.3e}",
        ranking.states,
        ranking.qualifying,
        ranking.disagree_qualifying,
        ranking.disagree_all,
        ranking.max_decision_regret,
        ranking.max_decision_value_error
    );
    if let Some(example) = &ranking.example {
        println!("{name}: first qualifying disagreement: {example}");
    }
}
fn times(horizon: f64, spacing: f64, last_gap: f64) -> Vec<f64> {
    let n = ((horizon - last_gap) / spacing).floor() as usize;
    (0..=n).map(|k| k as f64 * spacing).collect()
}

// ---------------------------------------------------------------------------

/// The reference solvers themselves: a closed form, and their own
/// refinement (each later comparison needs reference error far below the
/// production error it measures).
#[test]
fn reference_solvers_match_a_closed_form_and_their_own_refinement() {
    // One held action, one lot: −dV/dt = λ(g − V) − φ, V(T) = −κ, so
    // V(T − s) = g − φ/λ + (−κ − g + φ/λ)·exp(−λ s).
    let (lambda, g, phi, kappa, horizon) = (0.8, 1.7, 0.3, 2.5, 5.0);
    let problem = Finite {
        terminal: vec![0.0, -kappa],
        holds: vec![
            vec![Hold {
                id: "keep".into(),
                running: 0.0,
                jumps: vec![],
            }],
            vec![Hold {
                id: "ask".into(),
                running: -phi,
                jumps: vec![Jump {
                    label: "fill".into(),
                    rate: lambda,
                    to: 0,
                    reward: g,
                }],
            }],
        ],
        impulses: vec![vec![], vec![]],
    };
    let solution = problem.solve(horizon, 5_000);
    let mut largest: f64 = 0.0;
    for k in 0..=50 {
        let s = k as f64 * horizon / 50.0;
        let exact = g - phi / lambda + (-kappa - g + phi / lambda) * (-lambda * s).exp();
        largest = largest.max((solution.value(horizon - s, 1) - exact).abs());
    }
    println!("reference closed form: max error {largest:.3e}");
    assert!(largest < 1e-12, "{largest}");

    let (_, a) = finite_reference_self_check(&problem_a(), A_HORIZON, A_REFERENCE_STEPS);
    let (_, b) = *b_reference();
    let (_, c) = *belief_reference();
    println!("reference self-refinement change: a={a:.3e} b={b:.3e} c={c:.3e}");
    assert!(a < 1e-8, "{a}");
    assert!(b < 1e-3, "{b}");
    assert!(c < 1e-3, "{c}");
}

#[test]
fn problem_a_one_sided_quote_matches_the_reference() {
    let problem = problem_a();
    let r = release(&program_a(A_STEP));
    let (reference, self_change) =
        finite_reference_self_check(&problem, A_HORIZON, A_REFERENCE_STEPS);
    let error = finite_value_error(&r, &reference);
    // No action of problem a adds risk: W is the value itself.
    let ranking = finite_ranking(
        &r,
        &problem,
        &reference,
        &reference,
        &times(A_HORIZON, 0.25, A_REVIEW),
    );
    let (regret, per_state) = finite_regret(&r, &problem, A_HORIZON, A_REFERENCE_STEPS, &reference);
    report_budget("a", &r);
    println!(
        "a: value max_abs_error={error:.3e} vs numerical budget {:.3e} (reference self-change {self_change:.1e})",
        r.numerical
    );
    report_ranking("a", &ranking);
    println!("a: policy regret max={regret:.3e} per inventory={per_state:?}");
    println!(
        "a: V*(0, q) = {:.4?}",
        (0..=A_MAX_LOTS)
            .map(|q| reference.value(0.0, q))
            .collect::<Vec<_>>()
    );
    assert!(self_change < 0.01 * r.numerical, "reference not resolved");
    assert!(
        regret <= 2.0 * r.total,
        "policy regret {regret} exceeds 2B {}",
        2.0 * r.total
    );
    assert!(
        error <= r.numerical,
        "value error {error} exceeds the release's numerical budget {}",
        r.numerical
    );
    assert!(
        ranking.max_decision_value_error <= r.total,
        "decision value error {} exceeds the budget {}",
        ranking.max_decision_value_error,
        r.total
    );
    assert_eq!(ranking.disagree_qualifying, 0, "{:?}", ranking.example);
}

#[test]
fn problem_b_two_sided_quote_with_interventions_matches_the_reference() {
    let (problem, _) = problem_b();
    let r = release(&program_b(B_STEP, B_REVIEW));
    let (reference, self_change) = b_reference();
    let self_change = *self_change;
    let error = finite_value_error(&r, reference);
    let (regret, per_state) = finite_regret(&r, &problem, B_HORIZON, B_REFERENCE_STEPS, reference);
    let start = b_index(0, 0, 0, B_SLOTS);
    report_budget("b", &r);
    println!(
        "b: value max_abs_error={error:.3e} vs numerical budget {:.3e} (reference self-change {self_change:.1e})",
        r.numerical
    );
    println!(
        "b: policy regret max={regret:.3e}; from flat, no orders, full slots: {:.3e} (V* there {:.4})",
        per_state[start],
        reference.value(0.0, start)
    );
    // The intervention region the reference finds at t = 0 and near the end.
    for t in [0.0, B_HORIZON - 0.3] {
        let mut region = vec![];
        for q in -B_MAX_LOTS..=B_MAX_LOTS {
            for (bid, ask) in [(0, 0), (1, 1)] {
                let m = b_index(q, bid, ask, B_SLOTS);
                let best = problem.impulses[m]
                    .iter()
                    .map(|i| (i.id.as_str(), i.reward + reference.value(t, i.to)))
                    .filter(|(_, v)| *v >= reference.value(t, m) - 1e-12)
                    .map(|(id, _)| id)
                    .collect::<Vec<_>>();
                let production = chosen(&decide(&r, t, &finite_state(m, 100.0)));
                region.push(format!(
                    "q={q:+} bid={bid} ask={ask}: ref {best:?} prod {production}"
                ));
            }
        }
        println!(
            "b: t={t:.1} reference intervention set vs production decision:\n  {}",
            region.join("\n  ")
        );
    }
    assert!(self_change < 0.05 * r.numerical, "reference not resolved");
    assert!(
        error <= r.numerical,
        "value error {error} exceeds the release's numerical budget {}",
        r.numerical
    );
    assert!(
        regret <= 2.0 * r.total,
        "policy regret {regret} exceeds 2B {}",
        2.0 * r.total
    );
}

/// Decisions of problem b with review bound `review`: ranking against the
/// reference, and the value `decide` reports for its choice against the
/// reference value of that choice (the budget bounds the error of one action
/// value Q).
fn b_decisions(review: f64) -> (Released, Ranking) {
    let (problem, _) = problem_b();
    let r = release(&program_b(B_STEP, review));
    let (reference, _) = b_reference();
    let ranking = finite_ranking(
        &r,
        &problem,
        reference,
        b_restricted_reference(),
        &times(B_HORIZON, 0.25, review),
    );
    report_ranking(&format!("b (review {review} s)"), &ranking);
    println!(
        "b (review {review} s): budget total {:.3e}, 2B {:.3e}, restricted budget {:.3e}",
        r.total,
        2.0 * r.total,
        r.restricted_total
    );
    (r, ranking)
}
/// Regret of the gated production policy of problem b with review bound
/// `review`, against the paired bound 2B.
fn b_policy_regret(review: f64) -> (Released, f64) {
    let (problem, _) = problem_b();
    let r = release(&program_b(B_STEP, review));
    let (reference, _) = b_reference();
    let (regret, per_state) = finite_regret(&r, &problem, B_HORIZON, B_REFERENCE_STEPS, reference);
    let start = b_index(0, 0, 0, B_SLOTS);
    println!(
        "b (review {review} s): policy regret max {regret:.3e} vs 2B {:.3e}; from flat, no \
         orders, full slots {:.3e} of V* {:.4}; decision there at t=0: {}",
        2.0 * r.total,
        per_state[start],
        reference.value(0.0, start),
        chosen(&decide(&r, 0.0, &finite_state(start, 100.0)))
    );
    (r, regret)
}

#[test]
fn problem_b_decisions_at_the_release_review_bound_stay_within_the_budget() {
    let (r, ranking) = b_decisions(B_REVIEW);
    assert!(
        ranking.max_decision_value_error <= r.total,
        "decision value error {} exceeds the budget {}",
        ranking.max_decision_value_error,
        r.total
    );
    assert_eq!(ranking.disagree_qualifying, 0, "{:?}", ranking.example);
}

/// The same problem and budget with a ten times shorter review bound: the
/// online step error shrinks and the decisions agree where the reference
/// gap exceeds the bound. Locates the defect above in the decision step, not
/// in the offline solution (but see the regret test below).
#[test]
fn problem_b_decisions_with_a_short_review_step_stay_within_the_budget() {
    let (r, ranking) = b_decisions(0.01);
    assert!(
        ranking.max_decision_value_error <= r.total,
        "decision value error {} exceeds the budget {}",
        ranking.max_decision_value_error,
        r.total
    );
    assert!(ranking.qualifying > 0);
    assert_eq!(ranking.disagree_qualifying, 0, "{:?}", ranking.example);
}

/// T06 defect 2 (formerly ignored): with a 0.01 s review the old gate
/// compared posting now with keeping for one step, an advantage O(step)
/// below the bound, and never posted (regret 1.84, the whole optimal value).
/// Slow unoptimized (about 100 s).
#[test]
fn problem_b_gated_policy_with_a_short_review_step_keeps_its_regret_within_the_paired_bound() {
    let (r, regret) = b_policy_regret(0.01);
    assert!(
        regret <= 2.0 * r.total,
        "policy regret {regret} exceeds 2B {}",
        2.0 * r.total
    );
}

#[test]
fn problem_c_hidden_regime_pomdp_matches_the_belief_grid_reference() {
    let problem = problem_c();
    let r = release(&program_c(C_CELLS, C_STEP));
    let (reference, self_change) = belief_reference();
    let self_change = *self_change;
    let error = belief_value_error(&r, reference, C_CELLS);
    // Ranking at mesh nodes and midpoints.
    let mut ranking = Ranking::default();
    for t in times(C_HORIZON, 0.25, C_REVIEW) {
        for p in belief_points(C_CELLS) {
            let decision = decide(&r, t, &belief_state(p));
            let d = decision.next_review - t;
            let candidates: Vec<(String, f64, bool)> = problem
                .actions
                .iter()
                .map(|a| {
                    (
                        a.id.clone(),
                        reference.hold_value(&problem, a, t, p, d),
                        false,
                    )
                })
                .collect();
            // No action of problem c adds risk: W is the value itself (and
            // the gate never falls back).
            let reported: Vec<(String, f64)> =
                candidates.iter().map(|c| (c.0.clone(), c.1)).collect();
            ranking.add(
                format!("t={t:.2} p={p:.3}"),
                &candidates,
                &reported,
                reference.value(t, p),
                &decision,
                r.total,
                r.restricted_total,
            );
        }
    }
    // Policy regret: decisions at review times on a 201-point belief table.
    let review = 0.025;
    let reviews = (C_HORIZON / review).round() as usize;
    let table: Vec<Vec<usize>> = (0..reviews)
        .map(|k| {
            (0..=200)
                .map(|j| {
                    let id = chosen(&decide(
                        &r,
                        k as f64 * review,
                        &belief_state(j as f64 / 200.0),
                    ));
                    problem.actions.iter().position(|a| a.id == id).unwrap()
                })
                .collect()
        })
        .collect();
    let policy = |t: f64, p: f64| {
        let k = ((t / review + 1e-9).floor() as usize).min(reviews - 1);
        table[k][(p * 200.0).round() as usize]
    };
    let value = problem.evaluate(C_HORIZON, C_REFERENCE_STEPS, C_REFERENCE_CELLS, &policy);
    let regret = (0..=200)
        .map(|j| {
            let p = j as f64 / 200.0;
            reference.value(0.0, p) - value.value(0.0, p)
        })
        .fold(f64::NEG_INFINITY, f64::max);
    // Threshold of the quoting region at t = 0 (reference vs production).
    let threshold = |f: &dyn Fn(f64) -> bool| (0..=1000).map(|j| j as f64 / 1000.0).find(|p| f(*p));
    let reference_threshold = threshold(&|p| {
        reference.hold_value(&problem, &problem.actions[1], 0.0, p, C_REVIEW)
            > reference.hold_value(&problem, &problem.actions[0], 0.0, p, C_REVIEW)
    });
    let production_threshold =
        threshold(&|p| chosen(&decide(&r, 0.0, &belief_state(p))) == "quote");
    report_budget("c", &r);
    println!(
        "c: value max_abs_error={error:.3e} vs numerical budget {:.3e} (reference self-change {self_change:.1e})",
        r.numerical
    );
    report_ranking("c", &ranking);
    println!(
        "c: policy regret max={regret:.3e}; quote threshold P(calm) at t=0: reference {reference_threshold:?} production {production_threshold:?}; V*(0, p=0.5)={:.4}",
        reference.value(0.0, 0.5)
    );
    assert!(self_change < 0.05 * r.numerical, "reference not resolved");
    assert!(
        regret <= 2.0 * r.total,
        "policy regret {regret} exceeds 2B {}",
        2.0 * r.total
    );
    assert!(
        error <= r.numerical,
        "value error {error} exceeds the release's numerical budget {}",
        r.numerical
    );
    assert!(
        ranking.max_decision_value_error <= r.total,
        "decision value error {} exceeds the budget {}",
        ranking.max_decision_value_error,
        r.total
    );
    assert_eq!(ranking.disagree_qualifying, 0, "{:?}", ranking.example);
}

/// Halving the time step (a, b) and both the posterior mesh and the time
/// step (c) must shrink the error at least at the order the release's
/// Richardson factor assumes (`compile::ASSUMED_CONVERGENCE_ORDER`);
/// otherwise its interpolation and time terms under-estimate.
#[test]
fn refinement_reduces_the_error_at_least_at_the_assumed_order() {
    let assumed = mm_core::joint::compile::ASSUMED_CONVERGENCE_ORDER;
    let mut failures = vec![];
    let mut check = |name: &str, errors: &[(String, f64, f64)]| {
        for pair in errors.windows(2) {
            let order = (pair[0].1 / pair[1].1).log2();
            println!(
                "{name}: {} error={:.3e} budget={:.3e} -> {} error={:.3e} budget={:.3e}: observed order {order:.2}",
                pair[0].0, pair[0].1, pair[0].2, pair[1].0, pair[1].1, pair[1].2
            );
            if order.is_nan() || order < assumed {
                failures.push(format!(
                    "{name} {} -> {}: order {order:.2}",
                    pair[0].0, pair[1].0
                ));
            }
        }
    };
    let a = problem_a().solve(A_HORIZON, A_REFERENCE_STEPS);
    let errors: Vec<_> = [0.02, 0.01, 0.005]
        .iter()
        .map(|dt| {
            let r = release(&program_a(*dt));
            (format!("dt={dt}"), finite_value_error(&r, &a), r.numerical)
        })
        .collect();
    check("a", &errors);
    let (b, _) = b_reference();
    let errors: Vec<_> = [0.02, 0.01, 0.005]
        .iter()
        .map(|dt| {
            let r = release(&program_b(*dt, B_REVIEW));
            (format!("dt={dt}"), finite_value_error(&r, b), r.numerical)
        })
        .collect();
    check("b", &errors);
    let (c, _) = belief_reference();
    let errors: Vec<_> = [(10, 0.02), (20, 0.01), (40, 0.005)]
        .iter()
        .map(|(cells, dt)| {
            let r = release(&program_c(*cells, *dt));
            (
                format!("cells={cells} dt={dt}"),
                belief_value_error(&r, c, *cells),
                r.numerical,
            )
        })
        .collect();
    check("c", &errors);
    assert!(failures.is_empty(), "{failures:?}");
}

/// Critic finding (belief_qvi.rs:607): a scheduled batch law advances the
/// coordinates by their deterministic drift before its reward is valued,
/// and its reward books q'·m'(before) − q·m(before): a drift of a price
/// axis between batch start and `before` moves the value of the held
/// position by q·Δm, which no term books (the batch law refuses a wealth
/// rate). Such a law is refused at build.
#[test]
fn a_scheduled_law_drifting_a_price_axis_is_refused_at_build() {
    use mm_core::joint::belief_qvi::ScheduledLaw;
    let mut program = program_a(A_STEP);
    let flow = &mut program.modes[0].flows[0];
    assert_eq!(flow.id, "keep");
    flow.drift = vec![constant(1.0, 1)];
    flow.scheduled = Some(ScheduledLaw {
        interval: 0.01,
        receipt_jitter_seconds: 0.001,
        observations: vec![MarkedObservation {
            label: "tick".into(),
            kernel: matrix(&[vec![1.0]], 1),
            wealth: matrix(&[vec![0.0]], 1),
            reset: reset(0, 1),
        }],
    });
    let refused = program.compile().unwrap_err();
    assert!(refused.contains("price axis"), "{refused}");
    // Without the drift the same scheduled law builds.
    program.modes[0].flows[0].drift = vec![constant(0.0, 1)];
    program.compile().unwrap();
}

/// The continuous half of the same critic finding: between jumps a drift
/// b_m of the official mark moves the self-financing wealth q·m·u at the
/// rate q_i·u·b_m in hidden state i, which only the flow's wealth_rate_i
/// could carry and the compiler cannot verify. A continuous flow drifting
/// the mark axis of a held position is refused at build; in a flat mode
/// (q = 0 in every hidden state) the drift books nothing and is not refused
/// for this reason.
#[test]
fn a_continuous_flow_drifting_the_mark_of_a_held_position_is_refused_at_build() {
    let base = support::program(&support::config());
    let inventory = &base.joint_wealth[0].wealth.inventory;
    let held = inventory.iter().position(|row| row[0] != 0).unwrap();
    let flat = inventory.iter().position(|row| row[0] == 0).unwrap();
    let mut program = base.clone();
    program.modes[held].flows[0].drift[support::MARK] = constant(0.5, support::DIMENSION);
    let refused = program.compile().map(|_| ()).unwrap_err();
    assert!(
        refused.contains("mark axis of a held position"),
        "{refused}"
    );
    let mut program = base;
    program.modes[flat].flows[0].drift[support::MARK] = constant(0.5, support::DIMENSION);
    if let Err(error) = program.compile() {
        assert!(!error.contains("mark axis of a held position"), "{error}");
    }
}

// ---------------------------------------------------------------------------
// Problem d (independent review of the T06 gate): a refused risk-increasing
// action must leave a policy no worse than never adding risk.
//
// One lot long. States: 0 = long, no order (rank 2); 1 = long, ask resting
// (rank 1); 2 = flat (rank 0, value 0). Holding the lot costs c per second.
// "post_ask" (a Post: adds risk by the release's rule) moves 0 -> 1 at no
// cost; the resting ask fills at rate λ for g. "flatten" (a Reduce: adds no
// risk) pays s and goes flat; a lot left at the horizon also pays s.
//
// Closed forms, τ = T − t: the posted value is
//   v(τ) = v∞ + (−s − v∞)·e^{−λτ},  v∞ = g − c/λ,
// so V(long) = v(τ) = −s + δ(τ) with δ(τ) = (g − c/λ + s)(1 − e^{−λτ}) > 0,
// and the no-new-risk value is W(long) = −s (flatten now; keeping only
// costs). With δ below the gate bound B_V + B_W the post is refused, as it
// must be. What the decision then does matters: the remaining candidates
// are valued with the unrestricted continuation V̂, so "keep" is worth
// V̂(t + h) − c·h = −s + δ − c·h, more than "flatten" (−s) whenever
// δ > c·h. The decision keeps, the next review is in the same state, and it
// keeps again: it waits for a post the gate never admits and pays c per
// second, far below both V and W.
const D_HORIZON: f64 = 10.0;
const D_STEP: f64 = 0.01;
const D_REVIEW: f64 = 0.01;
const D_REFERENCE_STEPS: usize = 40_000;
const D_COST: f64 = 1.0; // c, money per second while long
const D_FILL_RATE: f64 = 1.0; // λ
const D_FILL_REWARD: f64 = 0.512; // g
const D_FLATTEN: f64 = 0.5; // s
fn problem_d() -> Finite {
    let keep = |running: f64, jumps: Vec<Jump>| Hold {
        id: "keep".into(),
        running,
        jumps,
    };
    let flatten = || Impulse {
        id: "flatten".into(),
        to: 2,
        reward: -D_FLATTEN,
    };
    Finite {
        terminal: vec![-D_FLATTEN, -D_FLATTEN, 0.0],
        holds: vec![
            vec![keep(-D_COST, vec![])],
            vec![keep(
                -D_COST,
                vec![Jump {
                    label: "ask_fill".into(),
                    rate: D_FILL_RATE,
                    to: 2,
                    reward: D_FILL_REWARD,
                }],
            )],
            vec![keep(0.0, vec![])],
        ],
        impulses: vec![
            vec![
                Impulse {
                    id: "post_ask".into(),
                    to: 1,
                    reward: 0.0,
                },
                flatten(),
            ],
            vec![flatten()],
            vec![],
        ],
    }
}
fn d_plan(id: &str) -> Plan {
    let action = match id {
        "post_ask" => Action::Post {
            key: OrderKey {
                id: 2,
                generation: 1,
            },
            side: -1,
            price: 101,
            lots: 1,
        },
        "flatten" => Action::Reduce {
            side: -1,
            lots: 1,
            limit: None,
        },
        other => panic!("unknown intervention {other}"),
    };
    Plan {
        commands: vec![Command {
            id: 1,
            after_ack: vec![],
            action,
        }],
    }
}
/// Independent review finding (fixed): when the gate refuses a
/// risk-increasing action whose proven advantage is inside the bound, the
/// decision falls back to the best remaining candidate *valued with the
/// unrestricted continuation* V̂, which assumes the refused action will be
/// taken at the next review. Here that is "keep", at every review: the
/// policy neither posts (refused) nor flattens (keep looks better by
/// δ − c·h), and holds the lot for most of the horizon. Its value is about
/// −8.7 against V = −0.488 and W = −0.5.
///
/// The property asserted is the gate's own claim, "adding risk only when
/// it is proven better than never adding it": the gated policy must be
/// worth at least the no-new-risk value W, up to the bounds.
#[test]
fn problem_d_a_refused_post_is_not_worse_than_never_adding_risk() {
    let problem = problem_d();
    let program = finite_program(&problem, &[2, 1, 0], &d_plan, D_HORIZON, D_STEP, D_REVIEW);
    // A release with a declared model error of 0.002 per declared term (a
    // production release declares its statistical and structural error;
    // the reference comparisons above declare 1e-12).
    let r = release_declaring(&program, 0.002);
    let reference = problem.solve(D_HORIZON, D_REFERENCE_STEPS);
    let restricted = without_risk(&problem, &r.artifact).solve(D_HORIZON, D_REFERENCE_STEPS);
    let bound = r.total + r.restricted_total;
    // Preconditions (closed forms above): V − W = δ(T) ≈ 0.012 at long, and
    // the gate rightly refuses the post because δ is inside its bound.
    let delta = reference.value(0.0, 0) - restricted.value(0.0, 0);
    let closed = (D_FILL_REWARD - D_COST / D_FILL_RATE + D_FLATTEN)
        * (1.0 - (-D_FILL_RATE * D_HORIZON).exp());
    assert!((delta - closed).abs() < 1e-6, "{delta} vs {closed}");
    assert!((restricted.value(0.0, 0) + D_FLATTEN).abs() < 1e-9);
    assert!(
        delta > D_COST * D_REVIEW && delta < bound,
        "{delta} {bound}"
    );
    let first = decide(&r, 0.0, &finite_state(0, 100.0));
    println!(
        "d: budget B_V {:.3e} B_W {:.3e}; V−W at long {delta:.4}; decision at t=0: {} \
         (advantage {:?}, epsilon {:?})",
        r.total,
        r.restricted_total,
        chosen(&first),
        first.advantage,
        first.epsilon_a
    );
    assert_ne!(chosen(&first), "post_ask", "the gate must refuse the post");
    let (_, regret) = finite_regret(&r, &problem, D_HORIZON, D_REFERENCE_STEPS, &reference);
    let gated = reference.value(0.0, 0) - regret[0];
    println!(
        "d: gated policy value from long {gated:.4}; optimum {:.4}; no-new-risk {:.4}",
        reference.value(0.0, 0),
        restricted.value(0.0, 0)
    );
    assert!(
        gated >= restricted.value(0.0, 0) - 2.0 * bound,
        "the gated policy is worth {gated}, below the no-new-risk value {} by more than \
         2(B_V + B_W) = {}",
        restricted.value(0.0, 0),
        2.0 * bound
    );
}

// Problem e (second independent review of the gate fallback, a35134a): the
// fallback to the restricted continuation applies only in a state that has
// a refused risk-increasing candidate. A state with no such candidate keeps
// the V̂ ranking, and V̂ there may still count on a post the gate refuses in
// the state it leads to. With a cycle between the two states the loss is
// paid on every turn:
//
//   state 0 "open"   (long, a request slot free): keep (−c per second),
//                    post_ask (→ state 2), release (+r, → state 1);
//   state 1 "closed" (long, no slot): keep (−c per second, the slot refills
//                    at rate ρ → state 0), flatten (−s0, → state 3);
//   state 2 "quoted" (long, ask resting): keep (−c per second, fill at rate
//                    λ with reward g → state 3), flatten (−s, → state 3);
//   state 3 flat.
//
// Far from the horizon (c = 1, λ = 1, g = 0.9, ρ = 5, r = 0.194,
// s0 = 0.306, s = 0.5):
//   V(2) = g − c/λ = −0.1,  V(0) = V(2) = −0.1 (post),
//   V(1) = max(−s0, V(0) − c/ρ) = max(−0.306, −0.3) = −0.3 (keep),
//   W(1) = max(−s0, W(0) − c/ρ) = −0.306 (flatten),  W(0) = r + W(1) = −0.112,
// so V − W = 0.012 at "open", inside the gate bound: the post is refused
// there and the fallback rightly takes "release" (the restricted policy).
// At "closed" nothing adds risk, so the decision ranks by V̂ and keeps
// (−0.3 against −0.306), waiting for the slot and the post that is refused
// again. Each turn of closed → open → closed earns r − c/ρ = −0.006, about
// five turns per second for ten seconds, where the no-new-risk policy
// flattens at once for −0.306.
const E_HORIZON: f64 = 10.0;
const E_STEP: f64 = 0.01;
const E_REVIEW: f64 = 0.01;
const E_REFERENCE_STEPS: usize = 40_000;
const E_COST: f64 = 1.0;
const E_FILL_RATE: f64 = 1.0;
const E_FILL_REWARD: f64 = 0.9;
const E_REFILL_RATE: f64 = 5.0;
const E_RELEASE: f64 = 0.194;
const E_FLATTEN_CLOSED: f64 = 0.306;
const E_FLATTEN_QUOTED: f64 = 0.5;
fn problem_e() -> Finite {
    let keep = |running: f64, jumps: Vec<Jump>| Hold {
        id: "keep".into(),
        running,
        jumps,
    };
    Finite {
        terminal: vec![
            E_RELEASE - E_FLATTEN_CLOSED,
            -E_FLATTEN_CLOSED,
            -E_FLATTEN_QUOTED,
            0.0,
        ],
        holds: vec![
            vec![keep(-E_COST, vec![])],
            vec![keep(
                -E_COST,
                vec![Jump {
                    label: "refill".into(),
                    rate: E_REFILL_RATE,
                    to: 0,
                    reward: 0.0,
                }],
            )],
            vec![keep(
                -E_COST,
                vec![Jump {
                    label: "ask_fill".into(),
                    rate: E_FILL_RATE,
                    to: 3,
                    reward: E_FILL_REWARD,
                }],
            )],
            vec![keep(0.0, vec![])],
        ],
        impulses: vec![
            vec![
                Impulse {
                    id: "post_ask".into(),
                    to: 2,
                    reward: 0.0,
                },
                Impulse {
                    id: "release".into(),
                    to: 1,
                    reward: E_RELEASE,
                },
            ],
            vec![Impulse {
                id: "flatten".into(),
                to: 3,
                reward: -E_FLATTEN_CLOSED,
            }],
            vec![Impulse {
                id: "flatten".into(),
                to: 3,
                reward: -E_FLATTEN_QUOTED,
            }],
            vec![],
        ],
    }
}
fn e_plan(id: &str) -> Plan {
    let key = OrderKey {
        id: 2,
        generation: 1,
    };
    let action = match id {
        "post_ask" => Action::Post {
            key,
            side: -1,
            price: 101,
            lots: 1,
        },
        "release" => Action::Cancel { key },
        "flatten" => Action::Reduce {
            side: -1,
            lots: 1,
            limit: None,
        },
        other => panic!("unknown intervention {other}"),
    };
    Plan {
        commands: vec![Command {
            id: 1,
            after_ack: vec![],
            action,
        }],
    }
}
#[test]
fn problem_e_waiting_for_a_refused_post_in_another_state_is_not_worse_than_never_adding_risk() {
    let problem = problem_e();
    let program = finite_program(
        &problem,
        &[3, 2, 1, 0],
        &e_plan,
        E_HORIZON,
        E_STEP,
        E_REVIEW,
    );
    let r = release_declaring(&program, 0.002);
    let reference = problem.solve(E_HORIZON, E_REFERENCE_STEPS);
    let restricted = without_risk(&problem, &r.artifact).solve(E_HORIZON, E_REFERENCE_STEPS);
    let bound = r.total + r.restricted_total;
    // Preconditions: the closed forms above, the post refused at "open"
    // (V − W inside the bound) and the restricted policy flattening at
    // "closed".
    let delta = reference.value(0.0, 0) - restricted.value(0.0, 0);
    assert!((delta - 0.012).abs() < 1e-4, "{delta}");
    assert!(delta < bound, "{delta} {bound}");
    assert!((restricted.value(0.0, 1) + E_FLATTEN_CLOSED).abs() < 1e-9);
    assert!((reference.value(0.0, 1) + 0.3).abs() < 1e-3);
    let open = decide(&r, 0.0, &finite_state(0, 100.0));
    let closed = decide(&r, 0.0, &finite_state(1, 100.0));
    println!(
        "e: budget B_V {:.3e} B_W {:.3e}; V−W at open {delta:.4}; decisions at t=0: open {} \
         closed {}",
        r.total,
        r.restricted_total,
        chosen(&open),
        chosen(&closed)
    );
    assert_ne!(chosen(&open), "post_ask", "the gate must refuse the post");
    let (_, regret) = finite_regret(&r, &problem, E_HORIZON, E_REFERENCE_STEPS, &reference);
    let gated = reference.value(0.0, 1) - regret[1];
    println!(
        "e: gated policy value from closed {gated:.4}; optimum {:.4}; no-new-risk {:.4}",
        reference.value(0.0, 1),
        restricted.value(0.0, 1)
    );
    assert!(
        gated >= restricted.value(0.0, 1) - 2.0 * bound,
        "the gated policy is worth {gated}, below the no-new-risk value {} by more than \
         2(B_V + B_W) = {}",
        restricted.value(0.0, 1),
        2.0 * bound
    );
}

// ---------------------------------------------------------------------------
// Independent review of the posterior transport fix (audit qvi.rs:335).

/// Three hidden states, no hidden transitions, one flow "keep" whose single
/// observed mark has hazards h = (2.91, 2.18, 1.58) by hidden state.
fn three_state_filter() -> mm_core::joint::belief_qvi::Model {
    let hazards = [2.91, 2.18, 1.58];
    let diagonal: Vec<Vec<f64>> = (0..3)
        .map(|i| {
            (0..3)
                .map(|j| if i == j { hazards[i] } else { 0.0 })
                .collect()
        })
        .collect();
    three_state_model(&diagonal)
}
/// Three hidden states, one flow "keep" with one mark "fill" of joint
/// kernel `kernel[i][j]` (hidden i before, j after).
fn three_state_model(kernel: &[Vec<f64>]) -> mm_core::joint::belief_qvi::Model {
    use mm_core::joint::belief_qvi::{Mode, Model};
    let d = 2;
    let diagonal = kernel;
    Model {
        execution_hash: None,
        identity: identity(),
        feature_version: "f".into(),
        observation_version: "o".into(),
        calibration_version: "c".into(),
        hidden_states: 3,
        dimension: d,
        modes: vec![Mode {
            resource_rank: 1,
            flows: vec![FlowSpec {
                scheduled: None,
                id: "keep".into(),
                plan: Plan::default(),
                hidden_rates: matrix(&vec![vec![0.0; 3]; 3], d),
                hidden_wealth: matrix(&vec![vec![0.0; 3]; 3], d),
                drift: vec![constant(0.0, d); d],
                variance: vec![constant(0.0, d); d],
                wealth_rate: vec![constant(1.0, d); 3],
                observations: vec![MarkedObservation {
                    label: "fill".into(),
                    kernel: matrix(diagonal, d),
                    wealth: matrix(&vec![vec![0.0; 3]; 3], d),
                    reset: reset(0, d),
                }],
            }],
            interventions: vec![],
            terminal: vec![constant(0.0, d); 3],
            resolved_boundary: None,
        }],
        risk_budgets: vec![],
        truncated_axes: vec![],
    }
}
/// Independent review finding (fixed; introduced by the transport fix): on
/// the face p_3 = 0 the filter drift of the explicit masses sums to zero,
/// b_1 + b_2 = p_1(h̄ − h_1) + p_2(h̄ − h_2) = 0, but in floating point it
/// is ±1 ulp. `row` now derives the implicit drift b_3 = −(b_1 + b_2) from
/// that sum and, when it rounds to a negative number at p_3 = 0, treats it
/// as an outward drift at the simplex boundary: the flow is dropped as an
/// unsupported operator. At p = (0.4, 0.6, 0) with the hazards above
/// b_1 + b_2 = +2.5e-16, so the only flow of the node disappears and the
/// node has no value, although the posterior just slides along the face to
/// (0.3, 0.7, 0). Correct: the implicit mass on its level 0 with a drift
/// within rounding of zero (|b_3| ≤ a few ulps of Σ|b_i|) does not move.
#[test]
fn posterior_face_nodes_keep_their_flow_with_three_hidden_states() {
    use mm_core::joint::qvi::InformationModel;
    let model = three_state_filter();
    model.validate().unwrap();
    let cells = 10;
    let domain = Domain {
        axes: vec![(0..=cells).map(|i| i as f64 / cells as f64).collect(); 2],
        modes: 1,
        simplex_prefix: 2,
        maximum_nodes: 1 << 20,
    };
    let face = State {
        mode: 0,
        coordinates: vec![0.4, 0.6],
    };
    // The premise: the model's explicit drifts at the face node sum to a
    // positive rounding residue (exactly zero in real arithmetic).
    let flows = model.flows(0.0, &face).unwrap();
    let sum: f64 = flows[0].drift.iter().sum();
    println!("face drift {:?}, sum {sum:e}", flows[0].drift);
    assert!(sum.abs() < 1e-15);
    let value = qvi::solve(&model, &domain, &options(0.05, 0.01), None).unwrap();
    let nodes = domain.nodes().unwrap();
    let earliest = value.slices.last().unwrap();
    let mut lost = vec![];
    for (i, node) in nodes.iter().enumerate() {
        let (a, b) = (node.coordinates[0], node.coordinates[1]);
        let viable = model.viable(0.0, node, false).unwrap();
        if viable && !earliest.supported[i] {
            lost.push((a, b));
        }
    }
    println!("viable nodes without a value: {lost:?}");
    assert!(
        value.value(0.0, &face, &model.version().unwrap()).is_ok(),
        "the face node (0.4, 0.6, 0) has no value"
    );
    assert!(lost.is_empty(), "{lost:?}");
}

/// Supplementary coverage (independent review, audit belief_qvi.rs:667):
/// the stored posterior prefix has Σ ≤ 1 exactly. The author's unit test
/// passes without the projection of `store_posterior` (dividing by the sum
/// of the same masses already gives Σ ≤ 1 for its numbers); here it does
/// not: with prior (0.133, 0.066, 0.801) and a kernel whose last column is
/// zero the two quotients are 0.6932348301073811 and 0.3067651698926191,
/// whose floating sum is 1 + 2^-52. Without the projection the stored
/// state has Σ > 1.
#[test]
fn a_stored_posterior_prefix_never_sums_above_one() {
    use mm_core::joint::qvi::InformationModel;
    let model = three_state_model(&[
        vec![0.52, 2.26, 0.0],
        vec![0.66, 0.58, 0.0],
        vec![1.9, 0.48, 0.0],
    ]);
    model.validate().unwrap();
    let prior = State {
        mode: 0,
        coordinates: vec![0.133, 0.066],
    };
    let next = model.observe(&prior, "keep", "fill").unwrap();
    let sum: f64 = next.coordinates.iter().sum();
    assert!(sum <= 1.0, "stored prefix sums to 1 + {:e}", sum - 1.0);
    assert!(sum > 1.0 - 1e-15, "{sum}");
    assert!(model.viable(0.0, &next, false).unwrap());
}

/// Quoting (mode 0) is filled at the time-dependent rate λ(t) = 1 + 6t for
/// a reward of 1 and then rests (mode 1, value 0).
struct RampingFill;
impl qvi::InformationModel for RampingFill {
    fn version(&self) -> mm_core::Result<String> {
        Ok("ramping-fill".into())
    }
    fn terminal(&self, _: f64, _: &State) -> mm_core::Result<f64> {
        Ok(0.0)
    }
    fn boundary(&self, _: f64, _: &State) -> mm_core::Result<Option<f64>> {
        Ok(None)
    }
    fn flows(&self, time: f64, state: &State) -> mm_core::Result<Vec<qvi::Flow>> {
        let jumps = if state.mode == 0 {
            vec![qvi::Jump {
                intensity: 1.0 + 6.0 * time,
                destination: State {
                    mode: 1,
                    coordinates: state.coordinates.clone(),
                },
                wealth_change: 1.0,
            }]
        } else {
            vec![]
        };
        Ok(vec![qvi::Flow {
            id: "keep".into(),
            drift: vec![0.0],
            variance: vec![0.0],
            jumps,
            wealth_rate: 0.0,
            implicit_drift: None,
        }])
    }
    fn interventions(&self, _: f64, _: &State) -> mm_core::Result<Vec<qvi::Intervention>> {
        Ok(vec![])
    }
    fn intervention_rank(&self, _: &State) -> mm_core::Result<u64> {
        Ok(0)
    }
}
/// Supplementary coverage (independent review, T06 defect 1): the
/// `online_step` budget term is the only bound on what the online hold
/// loses by freezing a time-dependent generator over a substep, and no
/// other test sees it nonzero (every other model here is time-independent,
/// so zeroing the measurement passes them all). With λ(t) = 1 + 6t the
/// exact hold value over a review of d is
///   H(t) = e^{−∫λ}·V̂(t + d, s) + ∫_0^d λ(t + u)·e^{−∫_0^u λ}·(1 + V̂(t + u, y)) du
/// (integrated here by RK4 on −H′ = λ(τ)(1 + V̂(τ, y) − H)); the online
/// value freezes λ at each substep's earlier end, a first-order error. The
/// measured halving change times the release's Richardson factor
/// 1/(1 − 2^-½) must cover it, and must not be zero.
#[test]
fn the_online_step_term_covers_the_freezing_of_a_time_dependent_generator() {
    let model = RampingFill;
    let domain = Domain {
        axes: vec![vec![0.0, 1.0]],
        modes: 2,
        simplex_prefix: 0,
        maximum_nodes: 16,
    };
    let value = qvi::solve(&model, &domain, &options(1.0, 0.01), None).unwrap();
    let review = 0.1;
    let (observed, compared) = value.online_step_change(&model, review).unwrap().unwrap();
    let richardson = 1.0 / (1.0 - 2_f64.powf(-0.5));
    let (s, y) = (finite_state(0, 0.5), finite_state(1, 0.5));
    let never = |_: &str| -> mm_core::Result<bool> { Ok(false) };
    let mut largest: f64 = 0.0;
    for k in 0..90 {
        let t = k as f64 * 0.01;
        let decision = value
            .decide(
                &model,
                t,
                &s,
                review,
                &qvi::Gate {
                    baseline: "keep",
                    value_bound: None,
                    restricted: None,
                    gated: None,
                    increases_risk: &never,
                },
            )
            .unwrap();
        let rate = |tau: f64| 1.0 + 6.0 * tau;
        let f = |tau: f64, h: f64| {
            rate(tau) * (1.0 + value.value(tau, &y, "ramping-fill").unwrap() - h)
        };
        let n = 4000;
        let step = review / n as f64;
        let mut hold = value.value(t + review, &s, "ramping-fill").unwrap();
        for i in 0..n {
            let tau = t + review - i as f64 * step;
            let k1 = f(tau, hold);
            let k2 = f(tau - step / 2.0, hold + step / 2.0 * k1);
            let k3 = f(tau - step / 2.0, hold + step / 2.0 * k2);
            let k4 = f((tau - step).max(0.0), hold + step * k3);
            hold += step * (k1 + 2.0 * k2 + 2.0 * k3 + k4) / 6.0;
        }
        largest = largest.max((decision.value - hold).abs());
    }
    println!(
        "ramping fill: online freezing error {largest:.3e}; halving change {observed:.3e} \
         over {compared} points; budget term {:.3e}",
        richardson * observed
    );
    assert!(
        largest > 1e-4,
        "the generator's time dependence must matter: {largest}"
    );
    assert!(observed > 0.0);
    assert!(
        richardson * observed >= largest,
        "online step term {} does not cover the freezing error {largest}",
        richardson * observed
    );
}

/// Supplementary coverage (second independent review, audit
/// belief_qvi.rs:435 / 667, the no-arrival half of the corrected
/// statement): a posterior on the face p_n = 0 (a mark ruled the last
/// hidden state out and no hidden transition returns to it) must survive
/// the no-arrival integration. On the face Σ_{i<n} p_i = 1 and the filter
/// drift sums to 0, so every RK4 stage keeps the sum at 1 up to rounding.
/// `survive_with_log_likelihood` accepts a trial within `simplex_slack`
/// (4nε) but projects only once, at the end: the rounding of the accepted
/// steps accumulates in the running state, passes the slack after several
/// hundred steps, and from then on every trial is "invalid posterior
/// simplex", the step is halved without end and the call fails. The same
/// integration from the interior prior never fails.
#[test]
fn a_posterior_on_the_face_survives_the_no_arrival_integration() {
    use mm_core::joint::belief_qvi::Propagation;
    let model = three_state_model(&[
        vec![0.52, 2.26, 0.0],
        vec![0.66, 0.58, 0.0],
        vec![1.9, 0.48, 0.0],
    ]);
    model.validate().unwrap();
    let options = Propagation {
        maximum_step: 0.002,
        maximum_steps: 2000,
        tolerance: 1e-8,
    };
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut uniform = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    let mut failures = Vec::new();
    let trials = 300;
    for trial in 0..trials {
        let a = uniform();
        let b = uniform() * (1.0 - a);
        let prior = State {
            mode: 0,
            coordinates: vec![a, b],
        };
        // The control: the same integration from the interior.
        model.survive(&prior, "keep", 0.0, 2.0, &options).unwrap();
        let face = model.observe(&prior, "keep", "fill").unwrap();
        assert!(model.probabilities(&face).unwrap()[2] <= 1e-15);
        match model.survive(&face, "keep", 0.0, 2.0, &options) {
            Ok(end) => {
                let p = model.probabilities(&end).unwrap();
                assert!(p[2] <= 1e-12, "{p:?}");
            }
            Err(error) => failures.push((trial, error)),
        }
    }
    println!(
        "face survival: {} of {trials} failed; first {:?}",
        failures.len(),
        failures.first()
    );
    assert!(
        failures.is_empty(),
        "{} of {trials}: {:?}",
        failures.len(),
        failures.first()
    );
}

/// Supplementary coverage (second independent review, audit qvi.rs:231 /
/// 335, the lattice snap of the transport): the online decision at a
/// posterior that is almost, but not exactly, on a vertex. Without hidden
/// transitions the no-arrival filter drives the mass of the higher-hazard
/// states to 0 exponentially (p_1' = p_1(h̄ − h_1) < 0) and never reaches
/// it, so p_1 = 10^-13 with a negative drift is an ordinary interior
/// state. `row` snaps a posterior coordinate within c·10^-12 of a level to
/// that level and then looks for the next level in the direction of the
/// drift; below level 0 there is none, the flow is reported as "outward
/// drift at unresolved truncation boundary" and dropped, and the decision
/// has no candidate left. Correct: a coordinate within the snap of level 0
/// (or of level 1) moving outward does not bound the transport step and is
/// held at its level (its motion is below the snap), as the rounding drift
/// of the implicit mass already is.
#[test]
fn the_online_decision_survives_a_posterior_within_the_snap_of_a_vertex() {
    use mm_core::joint::qvi::InformationModel;
    let model = three_state_filter();
    model.validate().unwrap();
    let cells = 10;
    let domain = Domain {
        axes: vec![(0..=cells).map(|i| i as f64 / cells as f64).collect(); 2],
        modes: 1,
        simplex_prefix: 2,
        maximum_nodes: 1 << 20,
    };
    let value = qvi::solve(&model, &domain, &options(0.05, 0.01), None).unwrap();
    let never = |_: &str| -> mm_core::Result<bool> { Ok(false) };
    let gate = qvi::Gate {
        baseline: "keep",
        value_bound: None,
        restricted: None,
        gated: None,
        increases_risk: &never,
    };
    let mut failures = Vec::new();
    for small in [1e-11, 1e-13, 1e-15, 1e-30] {
        let state = State {
            mode: 0,
            coordinates: vec![small, 0.3],
        };
        assert!(model.viable(0.0, &state, false).unwrap());
        let drift = &model.flows(0.0, &state).unwrap()[0].drift;
        assert!(drift[0] < 0.0 && drift[0] > -1e-10, "{drift:?}");
        match value.decide(&model, 0.0, &state, 0.01, &gate) {
            Ok(decision) => assert_eq!(chosen(&decision), "keep"),
            Err(error) => failures.push((small, error)),
        }
    }
    println!("near-vertex decisions failed: {failures:?}");
    assert!(failures.is_empty(), "{failures:?}");
}

/// Supplementary coverage (second independent review, T06 defect 2): the
/// gate's bound B_W is the budget of the released no-new-risk value Ŵ. It
/// must cover |Ŵ − W| against the reference solution of the restricted
/// problem (problem b without its risk-increasing actions) at every
/// released slice time and mode, as the value budget covers |V̂ − V|.
#[test]
fn problem_b_restricted_value_stays_within_its_own_budget() {
    let r = release(&program_b(B_STEP, B_REVIEW));
    let w = r.artifact.restricted_value.as_ref().unwrap();
    let reference = b_restricted_reference();
    let version = &w.model_version;
    let mut largest: f64 = 0.0;
    let mut compared = 0;
    for slice in &w.slices {
        for m in 0..b_modes() {
            let state = finite_state(m, 100.0);
            if let Ok(v) = w.value(slice.time, &state, version) {
                largest = largest.max((v - reference.value(slice.time, m)).abs());
                compared += 1;
            }
        }
    }
    println!(
        "b: restricted value max_abs_error={largest:.3e} over {compared} points vs B_W {:.3e}",
        r.restricted_total
    );
    assert!(compared > 0);
    assert!(
        largest <= r.restricted_total,
        "restricted value error {largest} exceeds its budget {}",
        r.restricted_total
    );
    // And Ŵ ≤ V̂ + (B_V + B_W) wherever both exist: W ≤ V.
    for slice in &w.slices {
        for m in 0..b_modes() {
            let state = finite_state(m, 100.0);
            if let (Ok(a), Ok(b)) = (
                w.value(slice.time, &state, version),
                r.artifact.value.value(slice.time, &state, version),
            ) {
                assert!(a <= b + r.total + r.restricted_total, "{a} {b}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Third independent review of T06 defect 2 (the gated value Û, 3ab3552).

/// Problem e with one static real axis x on which only the fill reward
/// depends: g(x) = 1.2 − 0.6·x (problem e itself at x = 1/2). The mesh has
/// the two nodes x = 0.4 and x = 0.5; at both the post is optimal, so V, W
/// and every candidate value are linear in x between them and the mesh
/// interpolation of V̂ and Ŵ is exact there.
struct SlotByLevel;
impl SlotByLevel {
    fn at(mode: usize, state: &State) -> State {
        State {
            mode,
            coordinates: state.coordinates.clone(),
        }
    }
}
impl qvi::InformationModel for SlotByLevel {
    fn version(&self) -> mm_core::Result<String> {
        Ok("slot-by-level".into())
    }
    fn terminal(&self, _: f64, state: &State) -> mm_core::Result<f64> {
        Ok([
            E_RELEASE - E_FLATTEN_CLOSED,
            -E_FLATTEN_CLOSED,
            -E_FLATTEN_QUOTED,
            0.0,
        ][state.mode])
    }
    fn boundary(&self, _: f64, _: &State) -> mm_core::Result<Option<f64>> {
        Ok(None)
    }
    fn flows(&self, _: f64, state: &State) -> mm_core::Result<Vec<qvi::Flow>> {
        let (wealth_rate, jumps) = match state.mode {
            0 => (-E_COST, vec![]),
            1 => (
                -E_COST,
                vec![qvi::Jump {
                    intensity: E_REFILL_RATE,
                    destination: Self::at(0, state),
                    wealth_change: 0.0,
                }],
            ),
            2 => (
                -E_COST,
                vec![qvi::Jump {
                    intensity: E_FILL_RATE,
                    destination: Self::at(3, state),
                    wealth_change: 1.2 - 0.6 * state.coordinates[0],
                }],
            ),
            _ => (0.0, vec![]),
        };
        Ok(vec![qvi::Flow {
            id: "keep".into(),
            drift: vec![0.0],
            variance: vec![0.0],
            jumps,
            wealth_rate,
            implicit_drift: None,
        }])
    }
    fn interventions(&self, _: f64, state: &State) -> mm_core::Result<Vec<qvi::Intervention>> {
        let act = |id: &str, to: usize, reward: f64| qvi::Intervention {
            id: id.into(),
            outcomes: vec![(1.0, Self::at(to, state), reward)],
        };
        Ok(match state.mode {
            0 => vec![act("post_ask", 2, 0.0), act("release", 1, E_RELEASE)],
            1 => vec![act("flatten", 3, -E_FLATTEN_CLOSED)],
            2 => vec![act("flatten", 3, -E_FLATTEN_QUOTED)],
            _ => vec![],
        })
    }
    fn intervention_rank(&self, state: &State) -> mm_core::Result<u64> {
        Ok([2, 1, 1, 0][state.mode])
    }
}
/// The gated value Û is solved with the gate's admissions at the mesh
/// nodes; online the gate admits at the actual state. Between a node where
/// the post is admitted and one where it is refused the two differ: U is
/// discontinuous across the admission boundary (by about the bound), Û at
/// an off-mesh state is the interpolation of the node values, so it carries
/// the admitted node's post in proportion to its weight, while the gate
/// refuses the post at the state itself. The ranking then counts on a
/// refused action again and problem e's cycle returns.
///
/// Numbers (far from the horizon, c = 1, λ = 1, ρ = 5, r = 0.194,
/// s0 = 0.306, bound B_V + B_W = 0.03; W(open) = −0.112, W(closed) = −0.306
/// for every x):
///   x = 0.4 (g = 0.96): V(quoted) = −0.04, margin 0.072 > 0.03, post
///     admitted: U(open) = −0.04, U(closed) = −0.04 − 1/5 = −0.24.
///   x = 0.5 (g = 0.9): margin 0.012, refused: U(open) = −0.112,
///     U(closed) = −0.306 (keep there is worth −0.312).
///   x = 0.48 (weights 0.2, 0.8; g = 0.912): Q̂_V(post) − Ŵ = 0.024 < 0.03,
///     refused online (rightly: V − W = 0.024 there). But at "closed"
///     Q̂_U(keep) = 0.2·(−0.24) + 0.8·(−0.312) = −0.2976 beats flatten
///     (−0.306), and at "open" release (0.194 + Û(closed) = −0.0988) beats
///     keep: closed → open → closed, r − c/ρ = −0.006 per turn for the whole
///     session, as in problem e before 3ab3552.
///
/// Required: the gated policy at x = 0.48 is worth at least
/// W − 2(B_V + B_W). The released value budget is honest here (V̂ is exact
/// in x on this cell). A sufficient rule: Û may count an action at a node
/// only if the online gate admits it at every state whose interpolation
/// stencil contains that node, i.e. solve U with A eroded by one mesh cell
/// (a ∈ A_U(v) iff a is admitted at every node sharing a cell with v) and
/// admit online at x only when a is admitted at every stencil node of x and
/// Q̂_V(x, a) − Ŵ(x) > B_V + B_W; then every admission Û counts on at a
/// stencil node of x is one the online gate grants at x.
#[test]
fn the_gated_value_between_an_admitting_and_a_refusing_node_is_not_worse_than_never_adding_risk() {
    let model = SlotByLevel;
    let domain = Domain {
        axes: vec![vec![0.4, 0.5]],
        modes: 4,
        simplex_prefix: 0,
        maximum_nodes: 64,
    };
    let solve_options = options(E_HORIZON, E_STEP);
    let value = qvi::solve(&model, &domain, &solve_options, None).unwrap();
    let no_risk = |_: &State, id: &str| -> mm_core::Result<bool> { Ok(id != "post_ask") };
    let restricted = qvi::solve(
        &qvi::Restricted {
            model: &model,
            admits: &no_risk,
        },
        &domain,
        &solve_options,
        Some(&value.slices.iter().map(|s| s.time).collect::<Vec<_>>()),
    )
    .unwrap();
    let (value_bound, restricted_bound) = (0.015, 0.015);
    let x = 0.48;
    let bound = value_bound + restricted_bound;
    let risk = |_: &State, id: &str| -> mm_core::Result<bool> { Ok(id == "post_ask") };
    let gated = qvi::solve(
        &qvi::Gated::new(&model, &value, &restricted, bound, E_REVIEW, "keep", &risk).unwrap(),
        &domain,
        &solve_options,
        None,
    )
    .unwrap();
    let posts = |id: &str| -> mm_core::Result<bool> { Ok(id == "post_ask") };
    let decide = |t: f64, mode: usize, x: f64| {
        chosen(
            &value
                .decide(
                    &model,
                    t,
                    &finite_state(mode, x),
                    E_REVIEW,
                    &qvi::Gate {
                        baseline: "keep",
                        value_bound: Some(value_bound),
                        restricted: Some((&restricted, restricted_bound)),
                        gated: Some(&gated),
                        increases_risk: &posts,
                    },
                )
                .unwrap(),
        )
    };
    // At x the model is problem e with the fill reward g(x).
    let mut problem = problem_e();
    problem.holds[2][0].jumps[0].reward = 1.2 - 0.6 * x;
    let reference = problem.solve(E_HORIZON, E_REFERENCE_STEPS);
    let no_risk_problem = Finite {
        impulses: problem
            .impulses
            .iter()
            .map(|i| i.iter().filter(|i| i.id != "post_ask").cloned().collect())
            .collect(),
        ..problem.clone()
    };
    let no_risk_reference = no_risk_problem.solve(E_HORIZON, E_REFERENCE_STEPS);
    // Preconditions: the released values are the reference values at x
    // (linear in x on this cell, exact interpolation), the post is admitted
    // at the node x = 0.4 and rightly refused at x (V − W inside the bound).
    let here = |m: usize| finite_state(m, x);
    for m in 0..4 {
        let v = value.value(0.0, &here(m), "slot-by-level").unwrap();
        let w = restricted.value(0.0, &here(m), "slot-by-level").unwrap();
        assert!((v - reference.value(0.0, m)).abs() < 5e-3, "{m} {v}");
        assert!(
            (w - no_risk_reference.value(0.0, m)).abs() < 5e-3,
            "{m} {w}"
        );
    }
    let delta = reference.value(0.0, 0) - no_risk_reference.value(0.0, 0);
    assert!((delta - 0.024).abs() < 1e-3 && delta < bound, "{delta}");
    assert_eq!(decide(0.0, 0, 0.4), "post_ask");
    assert_ne!(decide(0.0, 0, 0.5), "post_ask");
    assert_ne!(decide(0.0, 0, x), "post_ask");
    let reviews = (E_HORIZON / E_REVIEW).round() as usize;
    let table: Vec<Vec<Act>> = (0..reviews)
        .map(|k| {
            (0..4)
                .map(|m| {
                    let id = decide(k as f64 * E_REVIEW, m, x);
                    if let Some(a) = problem.holds[m].iter().position(|h| h.id == id) {
                        Act::Hold(a)
                    } else {
                        Act::Impulse(problem.impulses[m].iter().position(|i| i.id == id).unwrap())
                    }
                })
                .collect()
        })
        .collect();
    let policy = |t: f64, m: usize| {
        let k = ((t / E_REVIEW + 1e-9).floor() as usize).min(reviews - 1);
        table[k][m]
    };
    let worth = problem
        .evaluate(E_HORIZON, E_REFERENCE_STEPS, &policy)
        .value(0.0, 1);
    println!(
        "off-mesh gate: decisions at t=0, x={x}: open {} closed {}; Û(closed, x) {:.4}; gated \
         policy from closed {worth:.4}; no-new-risk {:.4}; optimum {:.4}; 2(B_V+B_W) {:.3}",
        decide(0.0, 0, x),
        decide(0.0, 1, x),
        gated.value(0.0, &here(1), "slot-by-level").unwrap(),
        no_risk_reference.value(0.0, 1),
        reference.value(0.0, 1),
        2.0 * bound
    );
    assert!(
        worth >= no_risk_reference.value(0.0, 1) - 2.0 * bound,
        "the gated policy at x = {x} is worth {worth}, below the no-new-risk value {} by more \
         than 2(B_V + B_W) = {}",
        no_risk_reference.value(0.0, 1),
        2.0 * bound
    );
}

/// Third independent review of the implicit-mass rounding rule (80c7ae4,
/// `row` in qvi.rs). On the face p_n = 0 the implicit drift is
/// b_n = −Σ_{i<n} b_i = 0 in real arithmetic. `row` treats the computed sum
/// as zero only within 4(d + 2)·ε·Σ|b_i|, which assumes every b_i carries a
/// few ulps of *relative* error. It does not: b_i = p_i·(h̄ − h_i) and the
/// difference h̄ − h_i cancels, so its absolute error is of order ε·h̄,
/// whatever its size; the error of Σ b_i is of order ε·Σ p_i·(h̄ + h_i), not
/// ε·Σ|b_i|. Where Σ|b_i| ≪ h̄ (a posterior close to a vertex, or hazards
/// with a small relative spread) the residue passes the threshold and, when
/// negative with p_n = 0, is read as an outward drift: the flow is dropped.
///
/// Examples (hazards 2.91, 2.18, 1.58): at p = (1 − 2^-5, 2^-5, 0) the
/// stored prefix sums to 1 exactly, Σ b_i ≈ +1e-16 against a threshold of
/// about 3e-18 and `decide` fails with "no admissible online action" (20
/// of the 44 points 2^-k tried); with hazards (100, 100.1, 100.2) five of
/// the nine interior face nodes of a 10-cell lattice lose their only flow
/// offline, and the loss then spreads inward one cell per step.
///
/// Correct: at p_n = 0 a posterior drift cannot be negative (b_n =
/// p_n(h̄ − h_n) + inflow ≥ 0), so a negative computed b_n on the level 0 is
/// rounding whatever its size relative to Σ|b_i|: take b_n = max(b_n, 0)
/// there (or have the model pass b_n itself, computed as p_n(h̄ − h_n) +
/// inflow, exactly 0 on the face).
#[test]
fn a_face_posterior_keeps_its_flow_whatever_the_size_of_the_drift() {
    use mm_core::joint::qvi::InformationModel;
    let cells = 10;
    let domain = Domain {
        axes: vec![(0..=cells).map(|i| i as f64 / cells as f64).collect(); 2],
        modes: 1,
        simplex_prefix: 2,
        maximum_nodes: 1 << 20,
    };
    let never = |_: &str| -> mm_core::Result<bool> { Ok(false) };
    let gate = qvi::Gate {
        baseline: "keep",
        value_bound: None,
        restricted: None,
        gated: None,
        increases_risk: &never,
    };
    // (a) online, on the face next to the vertex e_1.
    let model = three_state_filter();
    let value = qvi::solve(&model, &domain, &options(0.05, 0.01), None).unwrap();
    let mut failures = Vec::new();
    for k in 1..45 {
        let small = 2f64.powi(-k);
        let state = State {
            mode: 0,
            coordinates: vec![1.0 - small, small],
        };
        assert_eq!(state.coordinates[0] + state.coordinates[1], 1.0);
        assert!(model.viable(0.0, &state, false).unwrap());
        if let Err(error) = value.decide(&model, 0.0, &state, 0.01, &gate) {
            failures.push((k, error));
        }
    }
    println!("face decisions failed at (1 − 2^-k, 2^-k, 0): {failures:?}");
    // (b) offline, hazards with a small relative spread.
    let close = [100.0, 100.1, 100.2];
    let kernel: Vec<Vec<f64>> = (0..3)
        .map(|i| {
            (0..3)
                .map(|j| if i == j { close[i] } else { 0.0 })
                .collect()
        })
        .collect();
    let model = three_state_model(&kernel);
    model.validate().unwrap();
    let value = qvi::solve(&model, &domain, &options(0.0005, 0.0001), None).unwrap();
    // After five steps (the loss spreads to every node whose transport
    // reaches a lost face node, one cell per step).
    let earliest = value.slices.last().unwrap();
    let first: Vec<(f64, f64)> = domain
        .nodes()
        .unwrap()
        .iter()
        .enumerate()
        .filter(|(i, node)| {
            model.viable(0.0, node, false).unwrap() && !value.slices[1].supported[*i]
        })
        .map(|(_, node)| (node.coordinates[0], node.coordinates[1]))
        .collect();
    println!("close hazards: viable nodes without a value after one step: {first:?}");
    let lost: Vec<(f64, f64)> = domain
        .nodes()
        .unwrap()
        .iter()
        .enumerate()
        .filter(|(i, node)| model.viable(0.0, node, false).unwrap() && !earliest.supported[*i])
        .map(|(_, node)| (node.coordinates[0], node.coordinates[1]))
        .collect();
    println!("close hazards: viable nodes without a value: {lost:?}");
    assert!(failures.is_empty(), "{failures:?}");
    assert!(lost.is_empty(), "{lost:?}");
}

// ---------------------------------------------------------------------------
// The gated value's own error budget (fourth solver round, item 2).

/// Releases `program` and checks Û's budget B_U: every term known and
/// carrying its source, inside the artifact identity, and the gated policy
/// from `mode` worth at least W − (B_W + B_U), the bound of `qvi::Gated`.
fn gated_budget_case(name: &str, problem: &Finite, program: &Program, horizon: f64, mode: usize) {
    let steps = 40_000;
    let r = release_declaring(program, 0.002);
    let u = &r.artifact.gated_value.as_ref().expect("gated value").value;
    assert!(
        u.error.unknown_terms().is_empty(),
        "{name}: unknown gated budget terms {:?}",
        u.error.unknown_terms()
    );
    u.error.validate().unwrap();
    let b_u = u.error.total().unwrap();
    let hash = mm_core::joint::identity::fingerprint(&r.artifact).unwrap();
    let mut other = r.artifact.clone();
    other
        .gated_value
        .as_mut()
        .unwrap()
        .value
        .error
        .interpolation
        .as_mut()
        .unwrap()
        .money += 1.0;
    assert_ne!(
        mm_core::joint::identity::fingerprint(&other).unwrap(),
        hash,
        "{name}: the gated budget is outside the artifact identity"
    );
    let reference = problem.solve(horizon, steps);
    let restricted = without_risk(problem, &r.artifact).solve(horizon, steps);
    let (_, regret) = finite_regret(&r, problem, horizon, steps, &reference);
    let gated = reference.value(0.0, mode) - regret[mode];
    println!(
        "{name}: B_V {:.3e} B_W {:.3e} B_U {b_u:.3e}; gated policy {gated:.4}; no-new-risk {:.4}",
        r.total,
        r.restricted_total,
        restricted.value(0.0, mode)
    );
    assert!(
        gated >= restricted.value(0.0, mode) - (r.restricted_total + b_u),
        "{name}: the gated policy is worth {gated}, below W − (B_W + B_U) = {}",
        restricted.value(0.0, mode) - (r.restricted_total + b_u)
    );
}
/// Û gets its own budget B_U by the same three numerical estimates as V̂
/// and Ŵ (refined mesh, halved step, widened axes, plus the split online
/// substeps; the declared terms are the release's); it is part of the
/// artifact and its hash, and the gated policy keeps W − (B_W + B_U).
#[test]
fn the_gated_value_carries_its_own_budget_and_bounds_the_gated_policy() {
    let d = problem_d();
    let program = finite_program(&d, &[2, 1, 0], &d_plan, D_HORIZON, D_STEP, D_REVIEW);
    gated_budget_case("d", &d, &program, D_HORIZON, 0);
    let e = problem_e();
    let program = finite_program(&e, &[3, 2, 1, 0], &e_plan, E_HORIZON, E_STEP, E_REVIEW);
    gated_budget_case("e", &e, &program, E_HORIZON, 1);
}

// ---------------------------------------------------------------------------
// Support erosion at artificial truncation ends (fourth solver round, item 4).

/// A Hawkes memory coordinate m on [0, 5] (h = 0.25, 21 nodes): decay
/// −m, an excitation +0.5 at rate 2, reward rate 0.1 and terminal 0, so
/// that without truncation V(t, m) = 0.1·(T − t) at every m. `truncated`
/// marks the axis an artificial truncation (exit value: the close-out 0).
struct Memory {
    truncated: bool,
}
impl qvi::InformationModel for Memory {
    fn version(&self) -> mm_core::Result<String> {
        Ok(format!("memory-{}", self.truncated))
    }
    fn terminal(&self, _: f64, _: &State) -> mm_core::Result<f64> {
        Ok(0.0)
    }
    fn boundary(&self, _: f64, _: &State) -> mm_core::Result<Option<f64>> {
        Ok(None)
    }
    fn flows(&self, _: f64, state: &State) -> mm_core::Result<Vec<qvi::Flow>> {
        let m = state.coordinates[0];
        Ok(vec![qvi::Flow {
            id: "keep".into(),
            drift: vec![-m],
            variance: vec![0.0],
            jumps: vec![qvi::Jump {
                intensity: 2.0,
                destination: State {
                    mode: 0,
                    coordinates: vec![m + 0.5],
                },
                wealth_change: 0.0,
            }],
            wealth_rate: 0.1,
            implicit_drift: None,
        }])
    }
    fn interventions(&self, _: f64, _: &State) -> mm_core::Result<Vec<qvi::Intervention>> {
        Ok(vec![])
    }
    fn intervention_rank(&self, _: &State) -> mm_core::Result<u64> {
        Ok(0)
    }
    fn truncated_axes(&self) -> mm_core::Result<Vec<bool>> {
        Ok(if self.truncated { vec![true] } else { vec![] })
    }
    fn exit_value(&self, _: f64, _: &State) -> mm_core::Result<Option<f64>> {
        Ok(self.truncated.then_some(0.0))
    }
}
/// Review finding (qvi.rs support mask): a move beyond a mesh end dropped
/// the whole action and the support eroded by one node (or one jump) per
/// step whatever the step: on this memory axis 0 of 21 nodes kept a value
/// at T = 1 for any time step, although from m = 0 at least ten
/// excitations are needed to leave (P ≤ P(Poisson(2) ≥ 10) ≈ 4.6e-5).
/// A truncated axis keeps its support: a move beyond an end is an exit
/// valued with the close-out, and the truncation error at every node stays
/// within its exit bound P_m × amplitude (`qvi::exit_bound`), with the
/// one-sided Doob bound P⁺ ≤ S·τ/(r⁺ − D⁺τ)² (here D⁺ = 1, S = 0.5, the
/// lower end sealed: decay stops at 0 and no jump goes down).
#[test]
fn a_truncated_axis_keeps_its_support_and_its_error_within_the_exit_bound() {
    let domain = Domain {
        axes: vec![(0..=20).map(|i| i as f64 * 0.25).collect()],
        modes: 1,
        simplex_prefix: 0,
        maximum_nodes: 64,
    };
    let horizon = 1.0;
    let hard = qvi::solve(
        &Memory { truncated: false },
        &domain,
        &options(horizon, 0.01),
        None,
    )
    .unwrap();
    let eroded = hard
        .slices
        .last()
        .unwrap()
        .supported
        .iter()
        .filter(|s| **s)
        .count();
    println!("hard ends: {eroded} of 21 nodes supported at t = 0");
    let model = Memory { truncated: true };
    let value = qvi::solve(&model, &domain, &options(horizon, 0.01), None).unwrap();
    let start = value.slices.last().unwrap();
    assert!(start.supported.iter().all(|s| *s), "{:?}", start.supported);
    let bound = qvi::exit_bound(&model, &value).unwrap().unwrap();
    println!("exit bound: {bound:?}");
    assert!(
        (bound.amplitude - 0.1 * horizon).abs() < 1e-6,
        "{}",
        bound.amplitude
    );
    assert!(bound.axes[0].lower_sealed && !bound.axes[0].upper_sealed);
    let mut checked = 0;
    for (i, node) in domain.nodes().unwrap().iter().enumerate() {
        let exact = 0.1 * horizon;
        let error = (start.value[i] - exact).abs();
        let allowed = bound.probability_at(start.time, node) * bound.amplitude;
        assert!(
            error <= allowed + 1e-9,
            "m = {}: |V̂ − V| = {error} above the exit bound {allowed}",
            node.coordinates[0]
        );
        checked += 1;
    }
    // From m = 0: τ = 1, r⁺ = 5, D⁺ = 1, S = 2·0.5² = 0.5: P ≤ 0.5/16.
    let p0 = bound.probability_at(0.0, &finite_state(0, 0.0));
    assert!((p0 - 0.5 / 16.0).abs() < 1e-12, "{p0}");
    assert_eq!(checked, 21);
    // The budget term carries the bound: its money covers amplitude ×
    // probability, and a state whose exit probability exceeds the one the
    // term was computed with is not covered (no new risk is admitted there).
    let term = |money: f64| qvi::ErrorTerm {
        money,
        source: qvi::ErrorSource::TruncationExtension {
            extended_axes: vec![0],
            compared_points: 1,
            observed_change: 0.0,
            factor: 2.0,
            exit: Some(bound.clone()),
        },
    };
    let owed = bound.amplitude * bound.probability;
    assert!(term(owed).validate().is_ok());
    assert!(term(0.5 * owed).validate().is_err());
    let budget = ErrorBudget {
        state_truncation: Some(term(owed)),
        ..ErrorBudget::unknown()
    };
    assert!(!budget.covers(0.0, &finite_state(0, 0.0)));
    assert!(budget.covers(horizon, &finite_state(0, 0.0)));
}

// ---------------------------------------------------------------------------
// Fifth independent review (of 6f191f4, b39e32f, cb82c5d, a3c3d64).

/// `SlotByLevel` with a constant fill reward 0.96 (problem e's margin
/// 0.072 at every x) and a posting fee k(x) = 1.2·min(x − 0.4, 0.5 − x) on
/// the static axis: 0 at the two mesh nodes, 0.06 at x = 0.45.
struct SlotWithFee;
impl SlotWithFee {
    fn fee(x: f64) -> f64 {
        1.2 * (x - 0.4).min(0.5 - x)
    }
}
impl qvi::InformationModel for SlotWithFee {
    fn version(&self) -> mm_core::Result<String> {
        Ok("slot-with-fee".into())
    }
    fn terminal(&self, t: f64, state: &State) -> mm_core::Result<f64> {
        SlotByLevel.terminal(t, state)
    }
    fn boundary(&self, _: f64, _: &State) -> mm_core::Result<Option<f64>> {
        Ok(None)
    }
    fn flows(&self, t: f64, state: &State) -> mm_core::Result<Vec<qvi::Flow>> {
        let mut flows = SlotByLevel.flows(t, state)?;
        for flow in &mut flows {
            for jump in &mut flow.jumps {
                if state.mode == 2 {
                    jump.wealth_change = 0.96;
                }
            }
        }
        Ok(flows)
    }
    fn interventions(&self, t: f64, state: &State) -> mm_core::Result<Vec<qvi::Intervention>> {
        let mut all = SlotByLevel.interventions(t, state)?;
        for action in &mut all {
            if action.id == "post_ask" {
                action.outcomes[0].2 = -Self::fee(state.coordinates[0]);
            }
        }
        Ok(all)
    }
    fn intervention_rank(&self, state: &State) -> mm_core::Result<u64> {
        SlotByLevel.intervention_rank(state)
    }
}
/// Review finding on 6f191f4 (the residue its own note leaves open): the
/// online gate refuses at x an action that every stencil node of x admits
/// at every layer whenever the margin at x itself is not above the bound,
/// while Û at x (the interpolation of node values that all count on the
/// action) still counts on it. The ranking with Û then counts on a refused
/// action exactly as before the erosion, and problem e's cycle returns.
///
/// Example: fill reward 0.96 at every x, so the margin of the post at the
/// two nodes x = 0.4 and x = 0.5 is 0.072; a posting fee k(x) that is 0 at
/// the nodes and 0.06 at x = 0.45. Honest budgets: |V̂ − V| ≤ 0.06 on the
/// cell (V̂ interpolates the fee away), B_W = 0.005 (W never posts): bound
/// 0.065 < 0.072, so both nodes admit the post at every layer far from the
/// horizon and A_U = R there. At x = 0.45 the online margin is 0.072 − 0.06
/// = 0.012 ≤ 0.065: refused (rightly, V − W = 0.012 there). Û(closed, x) =
/// −0.24 > flatten (−0.306), so "closed" keeps, and at "open" release
/// (0.194 + Û(closed) = −0.046) is ranked with Û: closed → open → closed
/// for the whole session.
///
/// Required (the claim at `qvi::Gated`): the gated policy at x is worth at
/// least W − (B_W + B_U) for any honest B_U; here even with B_U as large as
/// the whole B_V + B_W + margin, i.e. at least W − 2(B_V + B_W).
#[test]
fn the_gated_value_inside_a_cell_whose_nodes_all_admit_is_not_worse_than_never_adding_risk() {
    let model = SlotWithFee;
    let domain = Domain {
        axes: vec![vec![0.4, 0.5]],
        modes: 4,
        simplex_prefix: 0,
        maximum_nodes: 64,
    };
    let solve_options = options(E_HORIZON, E_STEP);
    let value = qvi::solve(&model, &domain, &solve_options, None).unwrap();
    let no_risk = |_: &State, id: &str| -> mm_core::Result<bool> { Ok(id != "post_ask") };
    let restricted = qvi::solve(
        &qvi::Restricted {
            model: &model,
            admits: &no_risk,
        },
        &domain,
        &solve_options,
        Some(&value.slices.iter().map(|s| s.time).collect::<Vec<_>>()),
    )
    .unwrap();
    let (value_bound, restricted_bound) = (0.06, 0.005);
    let x = 0.45;
    let bound = value_bound + restricted_bound;
    let risk = |_: &State, id: &str| -> mm_core::Result<bool> { Ok(id == "post_ask") };
    let gated = qvi::solve(
        &qvi::Gated::new(&model, &value, &restricted, bound, E_REVIEW, "keep", &risk).unwrap(),
        &domain,
        &solve_options,
        None,
    )
    .unwrap();
    let posts = |id: &str| -> mm_core::Result<bool> { Ok(id == "post_ask") };
    let decide = |t: f64, mode: usize, x: f64| {
        chosen(
            &value
                .decide(
                    &model,
                    t,
                    &finite_state(mode, x),
                    E_REVIEW,
                    &qvi::Gate {
                        baseline: "keep",
                        value_bound: Some(value_bound),
                        restricted: Some((&restricted, restricted_bound)),
                        gated: Some(&gated),
                        increases_risk: &posts,
                    },
                )
                .unwrap(),
        )
    };
    // At x the model is problem e with fill reward 0.96 and the fee k(x).
    let mut problem = problem_e();
    problem.holds[2][0].jumps[0].reward = 0.96;
    problem.impulses[0][0].reward = -SlotWithFee::fee(x);
    let reference = problem.solve(E_HORIZON, E_REFERENCE_STEPS);
    let no_risk_problem = Finite {
        impulses: problem
            .impulses
            .iter()
            .map(|i| i.iter().filter(|i| i.id != "post_ask").cloned().collect())
            .collect(),
        ..problem.clone()
    };
    let no_risk_reference = no_risk_problem.solve(E_HORIZON, E_REFERENCE_STEPS);
    // Preconditions: the budgets are honest at x (|V̂ − V| ≤ B_V, |Ŵ − W| ≤
    // B_W in every mode), both nodes admit the post and x rightly refuses
    // it (V − W inside the bound).
    let here = |m: usize| finite_state(m, x);
    for m in 0..4 {
        let v = value.value(0.0, &here(m), "slot-with-fee").unwrap();
        let w = restricted.value(0.0, &here(m), "slot-with-fee").unwrap();
        assert!(
            (v - reference.value(0.0, m)).abs() <= value_bound + 1e-3,
            "{m} {v}"
        );
        assert!(
            (w - no_risk_reference.value(0.0, m)).abs() <= restricted_bound,
            "{m} {w}"
        );
    }
    let delta = reference.value(0.0, 0) - no_risk_reference.value(0.0, 0);
    assert!((delta - 0.012).abs() < 1e-3 && delta < bound, "{delta}");
    assert_eq!(decide(0.0, 0, 0.4), "post_ask");
    assert_eq!(decide(0.0, 0, 0.5), "post_ask");
    assert_ne!(decide(0.0, 0, x), "post_ask");
    let reviews = (E_HORIZON / E_REVIEW).round() as usize;
    let table: Vec<Vec<Act>> = (0..reviews)
        .map(|k| {
            (0..4)
                .map(|m| {
                    let id = decide(k as f64 * E_REVIEW, m, x);
                    if let Some(a) = problem.holds[m].iter().position(|h| h.id == id) {
                        Act::Hold(a)
                    } else {
                        Act::Impulse(problem.impulses[m].iter().position(|i| i.id == id).unwrap())
                    }
                })
                .collect()
        })
        .collect();
    let policy = |t: f64, m: usize| {
        let k = ((t / E_REVIEW + 1e-9).floor() as usize).min(reviews - 1);
        table[k][m]
    };
    let worth = problem
        .evaluate(E_HORIZON, E_REFERENCE_STEPS, &policy)
        .value(0.0, 1);
    println!(
        "all-admitting cell: decisions at t=0, x={x}: open {} closed {}; Û(closed, x) {:.4}; \
         gated policy from closed {worth:.4}; no-new-risk {:.4}; optimum {:.4}; 2(B_V+B_W) {:.3}",
        decide(0.0, 0, x),
        decide(0.0, 1, x),
        gated.value(0.0, &here(1), "slot-with-fee").unwrap(),
        no_risk_reference.value(0.0, 1),
        reference.value(0.0, 1),
        2.0 * bound
    );
    assert!(
        worth >= no_risk_reference.value(0.0, 1) - 2.0 * bound,
        "the gated policy at x = {x} is worth {worth}, below the no-new-risk value {} by more \
         than 2(B_V + B_W) = {}",
        no_risk_reference.value(0.0, 1),
        2.0 * bound
    );
}

/// The online half of the erosion (6f191f4): at x = 0.41 of `SlotByLevel`
/// the margin at the state itself passes (0.9·0.072 + 0.1·0.012 = 0.066 >
/// 0.03) but the stencil node x = 0.5 refuses the post, so the gated value
/// does not count on it there and the online gate must refuse it too.
#[test]
fn the_online_gate_refuses_a_post_one_of_its_stencil_nodes_refuses() {
    let model = SlotByLevel;
    let domain = Domain {
        axes: vec![vec![0.4, 0.5]],
        modes: 4,
        simplex_prefix: 0,
        maximum_nodes: 64,
    };
    let solve_options = options(E_HORIZON, E_STEP);
    let value = qvi::solve(&model, &domain, &solve_options, None).unwrap();
    let no_risk = |_: &State, id: &str| -> mm_core::Result<bool> { Ok(id != "post_ask") };
    let restricted = qvi::solve(
        &qvi::Restricted {
            model: &model,
            admits: &no_risk,
        },
        &domain,
        &solve_options,
        Some(&value.slices.iter().map(|s| s.time).collect::<Vec<_>>()),
    )
    .unwrap();
    let (value_bound, restricted_bound) = (0.015, 0.015);
    let bound = value_bound + restricted_bound;
    let risk = |_: &State, id: &str| -> mm_core::Result<bool> { Ok(id == "post_ask") };
    let gated = qvi::solve(
        &qvi::Gated::new(&model, &value, &restricted, bound, E_REVIEW, "keep", &risk).unwrap(),
        &domain,
        &solve_options,
        None,
    )
    .unwrap();
    let posts = |id: &str| -> mm_core::Result<bool> { Ok(id == "post_ask") };
    let decision = value
        .decide(
            &model,
            0.0,
            &finite_state(0, 0.41),
            E_REVIEW,
            &qvi::Gate {
                baseline: "keep",
                value_bound: Some(value_bound),
                restricted: Some((&restricted, restricted_bound)),
                gated: Some(&gated),
                increases_risk: &posts,
            },
        )
        .unwrap();
    let v = value
        .value(0.0, &finite_state(2, 0.41), "slot-by-level")
        .unwrap();
    let w = restricted
        .value(0.0, &finite_state(0, 0.41), "slot-by-level")
        .unwrap();
    assert!(v - w > bound, "margin at the state {}", v - w);
    assert_ne!(chosen(&decision), "post_ask");
}

/// `SlotByLevel` on two static axes (x, y): fill reward a − b·x −
/// c·(y − 0.5), linear in each coordinate. The no-new-risk value never
/// fills, so W does not depend on (x, y) and Ŵ is exact; V = W + the
/// positive part of a margin linear in (x, y).
struct SlotOnTwoAxes {
    a: f64,
    b: f64,
    c: f64,
    /// Release reward 0.194 + `release_slope`·(y − 0.5).
    release_slope: f64,
}
impl SlotOnTwoAxes {
    fn fill(&self, x: f64, y: f64) -> f64 {
        self.a - self.b * x - self.c * (y - 0.5)
    }
    fn release(&self, y: f64) -> f64 {
        E_RELEASE + self.release_slope * (y - 0.5)
    }
}
impl qvi::InformationModel for SlotOnTwoAxes {
    fn version(&self) -> mm_core::Result<String> {
        Ok("slot-on-two-axes".into())
    }
    fn terminal(&self, t: f64, state: &State) -> mm_core::Result<f64> {
        SlotByLevel.terminal(t, state)
    }
    fn boundary(&self, _: f64, _: &State) -> mm_core::Result<Option<f64>> {
        Ok(None)
    }
    fn flows(&self, _: f64, state: &State) -> mm_core::Result<Vec<qvi::Flow>> {
        let to = |mode: usize| State {
            mode,
            coordinates: state.coordinates.clone(),
        };
        let (wealth_rate, jumps) = match state.mode {
            0 => (-E_COST, vec![]),
            1 => (
                -E_COST,
                vec![qvi::Jump {
                    intensity: E_REFILL_RATE,
                    destination: to(0),
                    wealth_change: 0.0,
                }],
            ),
            2 => (
                -E_COST,
                vec![qvi::Jump {
                    intensity: E_FILL_RATE,
                    destination: to(3),
                    wealth_change: self.fill(state.coordinates[0], state.coordinates[1]),
                }],
            ),
            _ => (0.0, vec![]),
        };
        Ok(vec![qvi::Flow {
            id: "keep".into(),
            drift: vec![0.0; 2],
            variance: vec![0.0; 2],
            jumps,
            wealth_rate,
            implicit_drift: None,
        }])
    }
    fn interventions(&self, _: f64, state: &State) -> mm_core::Result<Vec<qvi::Intervention>> {
        let act = |id: &str, to: usize, reward: f64| qvi::Intervention {
            id: id.into(),
            outcomes: vec![(
                1.0,
                State {
                    mode: to,
                    coordinates: state.coordinates.clone(),
                },
                reward,
            )],
        };
        Ok(match state.mode {
            0 => vec![
                act("post_ask", 2, 0.0),
                act("release", 1, self.release(state.coordinates[1])),
            ],
            1 => vec![act("flatten", 3, -E_FLATTEN_CLOSED)],
            2 => vec![act("flatten", 3, -E_FLATTEN_QUOTED)],
            _ => vec![],
        })
    }
    fn intervention_rank(&self, state: &State) -> mm_core::Result<u64> {
        SlotByLevel.intervention_rank(state)
    }
}
/// Randomized search for the off-mesh cycle of the third review on two-axis
/// problems whose fill reward is linear in the coordinates (Ŵ is exact
/// everywhere and V̂ wherever one action is optimal over the cell): at
/// random off-mesh states, wherever the given budgets are honest at the
/// state, the gated policy keeps W − 2(B_V + B_W) from every mode.
/// `SOLVER_REVIEW_SAMPLES` sets the number of problems (default 6).
#[test]
fn the_gated_policy_at_random_off_mesh_states_of_two_axis_problems_keeps_the_no_new_risk_value() {
    let samples: usize = std::env::var("SOLVER_REVIEW_SAMPLES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(6);
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut uniform = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    let domain = Domain {
        axes: vec![vec![0.3, 0.4, 0.5, 0.6], vec![0.0, 0.5, 1.0]],
        modes: 4,
        simplex_prefix: 0,
        maximum_nodes: 256,
    };
    let (value_bound, restricted_bound) = (0.015, 0.015);
    let bound = value_bound + restricted_bound;
    let solve_options = options(E_HORIZON, E_STEP);
    let version = "slot-on-two-axes";
    let (mut checked, mut dishonest, mut admitted_somewhere) = (0, 0, 0);
    let mut failures = Vec::new();
    for sample in 0..samples {
        let model = SlotOnTwoAxes {
            a: 1.1 + 0.2 * uniform(),
            b: 0.3 + 0.6 * uniform(),
            c: 0.2 * (uniform() - 0.5),
            release_slope: 0.0,
        };
        let value = qvi::solve(&model, &domain, &solve_options, None).unwrap();
        let no_risk = |_: &State, id: &str| -> mm_core::Result<bool> { Ok(id != "post_ask") };
        let restricted = qvi::solve(
            &qvi::Restricted {
                model: &model,
                admits: &no_risk,
            },
            &domain,
            &solve_options,
            None,
        )
        .unwrap();
        let risk = |_: &State, id: &str| -> mm_core::Result<bool> { Ok(id == "post_ask") };
        let gated = qvi::solve(
            &qvi::Gated::new(&model, &value, &restricted, bound, E_REVIEW, "keep", &risk).unwrap(),
            &domain,
            &solve_options,
            None,
        )
        .unwrap();
        let posts = |id: &str| -> mm_core::Result<bool> { Ok(id == "post_ask") };
        for _ in 0..2 {
            let (x, y) = (0.3 + 0.3 * uniform(), uniform());
            let at = |mode: usize| State {
                mode,
                coordinates: vec![x, y],
            };
            let decide = |t: f64, mode: usize| {
                chosen(
                    &value
                        .decide(
                            &model,
                            t,
                            &at(mode),
                            E_REVIEW,
                            &qvi::Gate {
                                baseline: "keep",
                                value_bound: Some(value_bound),
                                restricted: Some((&restricted, restricted_bound)),
                                gated: Some(&gated),
                                increases_risk: &posts,
                            },
                        )
                        .unwrap(),
                )
            };
            let mut problem = problem_e();
            problem.holds[2][0].jumps[0].reward = model.fill(x, y);
            let steps = 10_000;
            let reference = problem.solve(E_HORIZON, steps);
            let no_risk_problem = Finite {
                impulses: problem
                    .impulses
                    .iter()
                    .map(|i| i.iter().filter(|i| i.id != "post_ask").cloned().collect())
                    .collect(),
                ..problem.clone()
            };
            let no_risk_reference = no_risk_problem.solve(E_HORIZON, steps);
            let honest = (0..4).all(|m| {
                (value.value(0.0, &at(m), version).unwrap() - reference.value(0.0, m)).abs()
                    <= value_bound
                    && (restricted.value(0.0, &at(m), version).unwrap()
                        - no_risk_reference.value(0.0, m))
                    .abs()
                        <= restricted_bound
            });
            if !honest {
                dishonest += 1;
                continue;
            }
            let reviews = (E_HORIZON / E_REVIEW).round() as usize;
            let table: Vec<Vec<Act>> = (0..reviews)
                .map(|k| {
                    (0..4)
                        .map(|m| {
                            let id = decide(k as f64 * E_REVIEW, m);
                            if let Some(a) = problem.holds[m].iter().position(|h| h.id == id) {
                                Act::Hold(a)
                            } else {
                                Act::Impulse(
                                    problem.impulses[m].iter().position(|i| i.id == id).unwrap(),
                                )
                            }
                        })
                        .collect()
                })
                .collect();
            if decide(0.0, 0) == "post_ask" {
                admitted_somewhere += 1;
            }
            let policy = |t: f64, m: usize| {
                let k = ((t / E_REVIEW + 1e-9).floor() as usize).min(reviews - 1);
                table[k][m]
            };
            let worth = problem.evaluate(E_HORIZON, steps, &policy);
            checked += 1;
            for m in 0..4 {
                let floor = no_risk_reference.value(0.0, m) - 2.0 * bound;
                if worth.value(0.0, m) < floor {
                    failures.push(format!(
                        "sample {sample} a={:.4} b={:.4} c={:.4} x={x:.4} y={y:.4} mode {m}: \
                         gated policy {:.4} below W − 2B = {floor:.4}",
                        model.a,
                        model.b,
                        model.c,
                        worth.value(0.0, m)
                    ));
                }
            }
        }
    }
    println!(
        "two-axis search: {checked} states checked ({admitted_somewhere} post at t = 0), \
         {dishonest} skipped (budget not honest at the state); failures: {failures:?}"
    );
    assert!(checked > 0);
    assert!(failures.is_empty(), "{failures:?}");
}

/// Review finding on the bound claimed at `qvi::Gated` (J^π ≥ W − (B_W +
/// B_U)): a sup-norm bound on the released values does not bound the value
/// of the policy that is greedy for them. The online policy loses the
/// one-step residual Û(t, x) − max_b Q̂_U(t, x, b) at every review, and the
/// sum over the reviews of a session is not bounded by sup|Û − U|.
///
/// Example without any gate admission (the post is never worth taking, so
/// V̂ = Ŵ = Û): the release reward is 0.194 + 0.014·(y − 0.5), so releasing
/// and waiting for the refill (cost c/ρ = 0.2 per turn) pays only above
/// y* = 0.93; the mesh has the nodes y = 0.5 (W(closed) = −0.306, flatten)
/// and y = 1 (the turn pays 0.001, W(closed) higher by the gain G of the
/// session's turns). At y = 0.575 the interpolated Ŵ(closed) = −0.306 +
/// 0.15·G makes keep (−0.2 + r(y) + Ŵ(closed)) look better than flatten
/// (−0.306) although a turn loses 0.2 − r(y) = 0.005 there: the policy
/// turns for the whole session. The honest sup-norm error of Ŵ on the cell
/// (measured below against the reference) is far smaller than the loss.
///
/// With the session residual ledger (ruling B) the claim is provable:
/// every review adds its residual ρ_k to Σ ρ_k, and once the sum exceeds the
/// session budget D the policy adds no risk and takes the safe exit
/// (`decide_exit`), so J ≥ W − (B_W + B_U) − D − (exit shortfall). Without
/// the ledger the greedy policy falls below W − (B_W + B_U) (printed); with
/// it, a Monte Carlo evaluation of the same problem stays above the bound.
#[test]
fn the_released_policy_keeps_the_no_new_risk_value_within_the_honest_sup_norm_budgets() {
    let model = SlotOnTwoAxes {
        a: 0.8,
        b: 0.0,
        c: 0.0,
        release_slope: 0.014,
    };
    let domain = Domain {
        axes: vec![vec![0.3, 0.4], vec![0.5, 1.0]],
        modes: 4,
        simplex_prefix: 0,
        maximum_nodes: 256,
    };
    let solve_options = options(E_HORIZON, E_STEP);
    let version = "slot-on-two-axes";
    let value = qvi::solve(&model, &domain, &solve_options, None).unwrap();
    let no_risk = |_: &State, id: &str| -> mm_core::Result<bool> { Ok(id != "post_ask") };
    let restricted = qvi::solve(
        &qvi::Restricted {
            model: &model,
            admits: &no_risk,
        },
        &domain,
        &solve_options,
        Some(&value.slices.iter().map(|s| s.time).collect::<Vec<_>>()),
    )
    .unwrap();
    let steps = 10_000;
    let problem_at = |y: f64| {
        let mut problem = problem_e();
        problem.holds[2][0].jumps[0].reward = 0.8;
        problem.impulses[0][1].reward = model.release(y);
        problem
    };
    let without_post = |problem: &Finite| Finite {
        impulses: problem
            .impulses
            .iter()
            .map(|i| i.iter().filter(|i| i.id != "post_ask").cloned().collect())
            .collect(),
        ..problem.clone()
    };
    // The honest sup-norm budgets over the cell (the values do not depend
    // on x): the largest |V̂ − V| and |Ŵ − W| at t = 0 over y and the modes.
    let x = 0.35;
    let mut honest: f64 = 0.0;
    for k in 0..=40 {
        let y = 0.5 + 0.5 * k as f64 / 40.0;
        let problem = problem_at(y);
        let reference = problem.solve(E_HORIZON, steps);
        let no_risk_reference = without_post(&problem).solve(E_HORIZON, steps);
        for m in 0..4 {
            let state = State {
                mode: m,
                coordinates: vec![x, y],
            };
            honest = honest
                .max((value.value(0.0, &state, version).unwrap() - reference.value(0.0, m)).abs())
                .max(
                    (restricted.value(0.0, &state, version).unwrap()
                        - no_risk_reference.value(0.0, m))
                    .abs(),
                );
        }
    }
    let (value_bound, restricted_bound) = (honest, honest);
    let bound = value_bound + restricted_bound;
    let risk = |_: &State, id: &str| -> mm_core::Result<bool> { Ok(id == "post_ask") };
    let gated = qvi::solve(
        &qvi::Gated::new(&model, &value, &restricted, bound, E_REVIEW, "keep", &risk).unwrap(),
        &domain,
        &solve_options,
        None,
    )
    .unwrap();
    let posts = |id: &str| -> mm_core::Result<bool> { Ok(id == "post_ask") };
    let y = 0.575;
    let gate = qvi::Gate {
        baseline: "keep",
        value_bound: Some(value_bound),
        restricted: Some((&restricted, restricted_bound)),
        gated: Some(&gated),
        increases_risk: &posts,
    };
    let at = |mode: usize| State {
        mode,
        coordinates: vec![x, y],
    };
    let decision =
        |t: f64, mode: usize| value.decide(&model, t, &at(mode), E_REVIEW, &gate).unwrap();
    let exit = |t: f64, mode: usize| {
        value
            .decide_exit(&model, t, &at(mode), E_REVIEW, &gate)
            .unwrap()
    };
    let problem = problem_at(y);
    let reference = problem.solve(E_HORIZON, steps);
    let no_risk_reference = without_post(&problem).solve(E_HORIZON, steps);
    let reviews = (E_HORIZON / E_REVIEW).round() as usize;
    let act = |m: usize, id: &str| {
        if let Some(a) = problem.holds[m].iter().position(|h| h.id == id) {
            Act::Hold(a)
        } else {
            Act::Impulse(problem.impulses[m].iter().position(|i| i.id == id).unwrap())
        }
    };
    // (greedy action, its residual, exit action, exit shortfall) per
    // review and mode.
    let mut greedy = vec![vec![Act::Hold(0); 4]; reviews];
    let mut residual = vec![vec![0.0_f64; 4]; reviews];
    let mut leave = vec![vec![Act::Hold(0); 4]; reviews];
    let mut shortfall: f64 = 0.0;
    for k in 0..reviews {
        let t = k as f64 * E_REVIEW;
        for m in 0..4 {
            let d = decision(t, m);
            greedy[k][m] = act(m, &chosen(&d));
            residual[k][m] = d.residual.unwrap_or(0.0).max(0.0);
            let e = exit(t, m);
            leave[k][m] = act(m, &chosen(&e));
            // W at the latch less what the exit is worth (the close-out law).
            shortfall = shortfall.max(no_risk_reference.value(t, m) - e.value);
        }
    }
    let greedy_policy = |t: f64, m: usize| {
        let k = ((t / E_REVIEW + 1e-9).floor() as usize).min(reviews - 1);
        greedy[k][m]
    };
    let worth_greedy = problem
        .evaluate(E_HORIZON, steps, &greedy_policy)
        .value(0.0, 1);
    // The session budget D (test-only): a tenth of the money the greedy
    // policy loses here.
    let budget = 0.1 * (no_risk_reference.value(0.0, 1) - worth_greedy).max(0.0);
    // Monte Carlo of the ledger policy (deterministic xorshift): reviews at
    // k·E_REVIEW, the review's decision applied at once (impulses chained,
    // each a decision that adds its residual), exact exponential jumps
    // between reviews, a jump re-deciding at once with the review's table
    // (as `Finite::evaluate` does).
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut uniform = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        ((seed >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    };
    let paths = 4000;
    let (mut sum, mut square) = (0.0, 0.0);
    for _ in 0..paths {
        let (mut m, mut wealth, mut ledger) = (1usize, 0.0_f64, 0.0_f64);
        for k in 0..reviews {
            let (start, finish) = (k as f64 * E_REVIEW, (k + 1) as f64 * E_REVIEW);
            let mut t = start;
            loop {
                // Decide (and chain impulses) at t in mode m.
                let hold = loop {
                    let a = if ledger > budget {
                        leave[k][m]
                    } else {
                        ledger += residual[k][m];
                        greedy[k][m]
                    };
                    match a {
                        Act::Impulse(i) => {
                            let i = &problem.impulses[m][i];
                            wealth += i.reward;
                            m = i.to;
                        }
                        Act::Hold(h) => break h,
                    }
                };
                let hold = &problem.holds[m][hold];
                let rate: f64 = hold.jumps.iter().map(|j| j.rate).sum();
                let wait = if rate > 0.0 {
                    -uniform().ln() / rate
                } else {
                    f64::INFINITY
                };
                if t + wait >= finish {
                    wealth += hold.running * (finish - t);
                    break;
                }
                wealth += hold.running * wait;
                t += wait;
                let mut pick = uniform() * rate;
                let jump = hold
                    .jumps
                    .iter()
                    .find(|j| {
                        pick -= j.rate;
                        pick <= 0.0
                    })
                    .unwrap_or(hold.jumps.last().unwrap());
                wealth += jump.reward;
                m = jump.to;
            }
        }
        wealth += problem.terminal[m];
        sum += wealth;
        square += wealth * wealth;
    }
    let mean = sum / paths as f64;
    let error = ((square / paths as f64 - mean * mean).max(0.0) / paths as f64).sqrt();
    // B_U ≤ the same sup-norm error here (Û = Ŵ: nothing is admitted).
    let floor = no_risk_reference.value(0.0, 1) - 2.0 * honest;
    println!(
        "greedy residual: honest sup-norm error {honest:.4}; decisions at t=0: open {} closed {}; \
         greedy policy from closed {worth_greedy:.4} (below W − (B_W + B_U) = {floor:.4}); \
         ledger policy with D = {budget:.4}: {mean:.4} ± {error:.4} (Monte Carlo, {paths} \
         paths); exit shortfall {shortfall:.4}; bound W − (B_W + B_U) − D − shortfall {:.4}; \
         optimal {:.4}",
        chosen(&decision(0.0, 0)),
        chosen(&decision(0.0, 1)),
        floor - budget - shortfall,
        reference.value(0.0, 1)
    );
    assert_ne!(chosen(&decision(0.0, 0)), "post_ask");
    assert!(
        mean + 3.0 * error >= floor - budget - shortfall.max(0.0),
        "the ledger policy at y = {y} is worth {mean} ± {error}, below W − (B_W + B_U) − D − \
         shortfall = {}",
        floor - budget - shortfall.max(0.0)
    );
}

/// `n` hidden states, one flow "keep" with one mark of joint kernel
/// `kernel[i][j]` and hidden transition rates `hidden[i][j]`.
fn filter_model(
    n: usize,
    kernel: &[Vec<f64>],
    hidden: &[Vec<f64>],
) -> mm_core::joint::belief_qvi::Model {
    use mm_core::joint::belief_qvi::{Mode, Model};
    let d = n - 1;
    Model {
        execution_hash: None,
        identity: identity(),
        feature_version: "f".into(),
        observation_version: "o".into(),
        calibration_version: "c".into(),
        hidden_states: n,
        dimension: d,
        modes: vec![Mode {
            resource_rank: 1,
            flows: vec![FlowSpec {
                scheduled: None,
                id: "keep".into(),
                plan: Plan::default(),
                hidden_rates: matrix(hidden, d),
                hidden_wealth: matrix(&vec![vec![0.0; n]; n], d),
                drift: vec![constant(0.0, d); d],
                variance: vec![constant(0.0, d); d],
                wealth_rate: vec![constant(1.0, d); n],
                observations: vec![MarkedObservation {
                    label: "fill".into(),
                    kernel: matrix(kernel, d),
                    wealth: matrix(&vec![vec![0.0; n]; n], d),
                    reset: reset(0, d),
                }],
            }],
            interventions: vec![],
            terminal: vec![constant(0.0, d); n],
            resolved_boundary: None,
        }],
        risk_budgets: vec![],
        truncated_axes: vec![],
    }
}
/// Review of cb82c5d on 3 to 6 hidden states with hazards whose relative
/// spread is tiny (1e-9), ordinary, a factor 4 per state, or huge (twelve
/// decades), with and without hidden transitions: every viable lattice
/// node keeps its flow offline, the drift of a zero mass (explicit or
/// implicit) is never negative, and the online decision succeeds on faces,
/// at vertices and next to them (masses 2^-k down to the subnormal range).
///
/// Finding: the fix covers the level 0 only. A mass stored as exactly 1
/// next to a mass below its resolution (1 − 2^-k rounds to 1.0 for
/// k ≥ 54; the normalized posterior (1 − 2^-60, 2^-60, 0) is stored as
/// [1.0, 2^-60]) gets the drift b_i = p_i(h̄ − h_i) with h̄ = h_i + 2^-60·h_j
/// above h_i as soon as h_j·2^-k is at least half an ulp of h_i (hazard
/// ratio about 3 at k = 55): positive at the level 1, read as an outward drift,
/// the flow is dropped and `decide` fails with "no admissible online
/// action". With hazards 1 and 4 per second this is the posterior after
/// about 13 s without an arrival. The same holds for the implicit mass
/// (remainder 1 − 2^-60 = 1.0).
///
/// Correct: at p_i = 1 every other mass is 0 and b_i = −Σ_j A_ij ≤ 0
/// exactly (h̄ = h_i); a positive computed b_i on the level 1 comes from
/// masses below the resolution of 1 − p_i and is rounding of order ε·h:
/// b_i = min(b_i, 0) there, for the explicit masses and the implicit one,
/// as b_i = max(b_i, 0) at p_i = 0.
#[test]
fn face_and_vertex_posteriors_of_three_to_six_hidden_states_keep_their_flow() {
    use mm_core::joint::qvi::InformationModel;
    let never = |_: &str| -> mm_core::Result<bool> { Ok(false) };
    let gate = qvi::Gate {
        baseline: "keep",
        value_bound: None,
        restricted: None,
        gated: None,
        increases_risk: &never,
    };
    let mut seed: u64 = 0x1234_5678_9ABC_DEF1;
    let mut uniform = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    let mut problems = Vec::new();
    let mut cases = 0;
    for (n, cells) in [(3, 8), (4, 6), (5, 4), (6, 3)] {
        let hazard_sets: Vec<Vec<f64>> = vec![
            (0..n).map(|i| 100.0 * (1.0 + 1e-9 * i as f64)).collect(),
            (0..n).map(|i| 2.91 - 0.37 * i as f64).collect(),
            (0..n).map(|i| 4f64.powi(i as i32)).collect(),
            (0..n).map(|i| 4f64.powi((n - 1 - i) as i32)).collect(),
            (0..n)
                .map(|i| 10f64.powf(-6.0 + 12.0 * i as f64 / (n - 1) as f64))
                .collect(),
            (0..n)
                .map(|i| 10f64.powf(6.0 - 12.0 * i as f64 / (n - 1) as f64))
                .collect(),
        ];
        for hazards in &hazard_sets {
            for transitions in [false, true] {
                let kernel: Vec<Vec<f64>> = (0..n)
                    .map(|i| {
                        (0..n)
                            .map(|j| if i == j { hazards[i] } else { 0.0 })
                            .collect()
                    })
                    .collect();
                let hidden: Vec<Vec<f64>> = (0..n)
                    .map(|i| {
                        (0..n)
                            .map(|j| {
                                if transitions && i != j {
                                    0.7 * uniform()
                                } else {
                                    0.0
                                }
                            })
                            .collect()
                    })
                    .collect();
                let model = filter_model(n, &kernel, &hidden);
                model.validate().unwrap();
                let domain = Domain {
                    axes: vec![(0..=cells).map(|i| i as f64 / cells as f64).collect(); n - 1],
                    modes: 1,
                    simplex_prefix: n - 1,
                    maximum_nodes: 1 << 20,
                };
                let largest = hazards.iter().cloned().fold(0.0, f64::max);
                let horizon = 2.0 / largest;
                let label = format!("n={n} hazards={hazards:?} transitions={transitions}");
                let value =
                    match qvi::solve(&model, &domain, &options(horizon, horizon / 4.0), None) {
                        Ok(value) => value,
                        Err(error) => {
                            problems.push(format!("{label}: solve: {error}"));
                            continue;
                        }
                    };
                let earliest = value.slices.last().unwrap();
                let lost = domain
                    .nodes()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .filter(|(i, node)| {
                        model.viable(0.0, node, false).unwrap() && !earliest.supported[*i]
                    })
                    .count();
                if lost > 0 {
                    problems.push(format!("{label}: {lost} viable nodes without a value"));
                }
                // Online states: vertices, points next to a vertex along an
                // edge, random points of random faces.
                let mut states: Vec<Vec<f64>> = Vec::new();
                for v in 0..n {
                    let mut p = vec![0.0; n];
                    p[v] = 1.0;
                    states.push(p);
                    for k in [
                        1, 5, 20, 40, 52, 53, 54, 55, 56, 58, 60, 64, 200, 1000, 1070,
                    ] {
                        let small = 2f64.powi(-k);
                        let other = (v + 1 + (k as usize % (n - 1))) % n;
                        let mut p = vec![0.0; n];
                        p[v] = 1.0 - small;
                        p[other] = small;
                        states.push(p);
                    }
                }
                for _ in 0..40 {
                    let mut p: Vec<f64> = (0..n)
                        .map(|_| if uniform() < 0.4 { 0.0 } else { uniform() })
                        .collect();
                    let total: f64 = p.iter().sum();
                    if total == 0.0 {
                        continue;
                    }
                    p.iter_mut().for_each(|x| *x /= total);
                    states.push(p);
                }
                for p in states {
                    let mut prefix = p[..n - 1].to_vec();
                    if qvi::project_posterior_prefix(&mut prefix).is_err() {
                        continue;
                    }
                    let state = State {
                        mode: 0,
                        coordinates: prefix.clone(),
                    };
                    cases += 1;
                    let remainder = qvi::posterior_remainder(&prefix).unwrap();
                    match model.flows(0.0, &state) {
                        Ok(flows) => {
                            for flow in flows {
                                for (i, x) in prefix.iter().enumerate() {
                                    if *x == 0.0 && flow.drift[i] < 0.0 {
                                        problems.push(format!(
                                            "{label}: p={prefix:?}: drift {} of the zero mass {i}",
                                            flow.drift[i]
                                        ));
                                    }
                                }
                                let implicit = flow.implicit_drift.unwrap();
                                if remainder == 0.0 && implicit < 0.0 {
                                    problems.push(format!(
                                        "{label}: p={prefix:?}: implicit drift {implicit} on the face"
                                    ));
                                }
                            }
                        }
                        Err(error) => problems.push(format!("{label}: p={prefix:?}: {error}")),
                    }
                    if let Err(error) = value.decide(&model, 0.0, &state, horizon / 4.0, &gate) {
                        problems.push(format!("{label}: p={prefix:?}: decide: {error}"));
                    }
                }
            }
        }
    }
    println!(
        "posterior extremes: {cases} online states; problems: {}",
        problems.len()
    );
    for problem in problems.iter().take(400) {
        println!("  {problem}");
    }
    assert!(cases > 1000);
    assert!(
        problems.is_empty(),
        "{} problems, first: {}",
        problems.len(),
        problems[0]
    );
}

/// `Memory` with the reward rate r0 + r1·m: without truncation
/// V(t, m) = a(τ) + b(τ)·m, b = r1·(1 − e^{−τ}), a = r0·τ + r1·(τ − 1 +
/// e^{−τ}) (decay rate 1, excitation +0.5 at rate 2, τ = T − t).
struct RewardedMemory {
    r0: f64,
    r1: f64,
}
impl qvi::InformationModel for RewardedMemory {
    fn version(&self) -> mm_core::Result<String> {
        Ok("rewarded-memory".into())
    }
    fn terminal(&self, _: f64, _: &State) -> mm_core::Result<f64> {
        Ok(0.0)
    }
    fn boundary(&self, _: f64, _: &State) -> mm_core::Result<Option<f64>> {
        Ok(None)
    }
    fn flows(&self, _: f64, state: &State) -> mm_core::Result<Vec<qvi::Flow>> {
        let m = state.coordinates[0];
        Ok(vec![qvi::Flow {
            id: "keep".into(),
            drift: vec![-m],
            variance: vec![0.0],
            jumps: vec![qvi::Jump {
                intensity: 2.0,
                destination: State {
                    mode: 0,
                    coordinates: vec![m + 0.5],
                },
                wealth_change: 0.0,
            }],
            wealth_rate: self.r0 + self.r1 * m,
            implicit_drift: None,
        }])
    }
    fn interventions(&self, _: f64, _: &State) -> mm_core::Result<Vec<qvi::Intervention>> {
        Ok(vec![])
    }
    fn intervention_rank(&self, _: &State) -> mm_core::Result<u64> {
        Ok(0)
    }
    fn truncated_axes(&self) -> mm_core::Result<Vec<bool>> {
        Ok(vec![true])
    }
    fn exit_value(&self, _: f64, _: &State) -> mm_core::Result<Option<f64>> {
        Ok(Some(0.0))
    }
}
/// Review of a3c3d64: for rewards that grow, fall or change sign along the
/// truncated memory axis, the value on [0, 5] differs from the value on
/// the doubled range [0, 10] and from the untruncated closed form by at
/// most exit probability × amplitude at every node (`qvi::exit_bound` of
/// the narrow solve), and no node loses its support on either mesh.
#[test]
fn doubling_a_truncated_axis_changes_the_value_by_at_most_the_exit_bound() {
    let horizon = 1.0;
    let mesh = |cells: usize| Domain {
        axes: vec![(0..=cells).map(|i| i as f64 * 0.25).collect()],
        modes: 1,
        simplex_prefix: 0,
        maximum_nodes: 128,
    };
    for (r0, r1) in [
        (0.1, 0.0),
        (-0.1, 0.0),
        (0.0, 0.1),
        (0.0, -0.1),
        (0.1, -0.1),
        (-0.05, 0.3),
        (0.0, 1.0),
    ] {
        let model = RewardedMemory { r0, r1 };
        let narrow = qvi::solve(&model, &mesh(20), &options(horizon, 0.002), None).unwrap();
        let wide = qvi::solve(&model, &mesh(40), &options(horizon, 0.002), None).unwrap();
        for value in [&narrow, &wide] {
            assert!(value.slices.iter().all(|s| s.supported.iter().all(|x| *x)));
        }
        let bound = qvi::exit_bound(&model, &narrow).unwrap().unwrap();
        let start = narrow.slices.last().unwrap();
        let decay = (-horizon).exp();
        for (i, node) in mesh(20).nodes().unwrap().iter().enumerate() {
            let m = node.coordinates[0];
            let exact = r0 * horizon + r1 * (horizon - 1.0 + decay) + r1 * (1.0 - decay) * m;
            let doubled = wide.value(start.time, node, "rewarded-memory").unwrap();
            let allowed = bound.probability_at(start.time, node) * bound.amplitude;
            // 2e-3·amplitude: the discretization error of both solves.
            let slack = 2e-3 * bound.amplitude + 1e-9;
            assert!(
                (start.value[i] - doubled).abs() <= allowed + slack,
                "r = {r0} + {r1}·m, m = {m}: doubling moves the value by {}, exit bound {allowed}",
                (start.value[i] - doubled).abs()
            );
            assert!(
                (start.value[i] - exact).abs() <= allowed + 5.0 * slack,
                "r = {r0} + {r1}·m, m = {m}: truncation error {}, exit bound {allowed}",
                (start.value[i] - exact).abs()
            );
        }
    }
}

/// An inventory axis q ∈ {−2, …, 2} (a hard limit): the fill of the resting
/// order moves q by one lot; at a limit the model itself forbids the quote
/// that would cross it ("keep" has no fill there, "quote" is not offered).
/// A second action, "overreach", fills two lots and would cross the limit
/// from the two outer nodes on each side.
struct Inventory;
impl qvi::InformationModel for Inventory {
    fn version(&self) -> mm_core::Result<String> {
        Ok("inventory".into())
    }
    fn terminal(&self, _: f64, state: &State) -> mm_core::Result<f64> {
        Ok(-0.1 * state.coordinates[0].abs())
    }
    fn boundary(&self, _: f64, _: &State) -> mm_core::Result<Option<f64>> {
        Ok(None)
    }
    fn flows(&self, _: f64, state: &State) -> mm_core::Result<Vec<qvi::Flow>> {
        let q = state.coordinates[0];
        let flow = |id: &str, lots: f64, reward: f64| qvi::Flow {
            id: id.into(),
            drift: vec![0.0],
            variance: vec![0.0],
            jumps: if lots == 0.0 {
                vec![]
            } else {
                vec![qvi::Jump {
                    intensity: 1.0,
                    destination: State {
                        mode: 0,
                        coordinates: vec![q + lots],
                    },
                    wealth_change: reward,
                }]
            },
            wealth_rate: 0.0,
            implicit_drift: None,
        };
        let mut flows = vec![flow("keep", 0.0, 0.0)];
        if q < 2.0 {
            flows.push(flow("quote", 1.0, 0.3));
        }
        flows.push(flow("overreach", 2.0, 0.7));
        Ok(flows)
    }
    fn interventions(&self, _: f64, _: &State) -> mm_core::Result<Vec<qvi::Intervention>> {
        Ok(vec![])
    }
    fn intervention_rank(&self, _: &State) -> mm_core::Result<u64> {
        Ok(0)
    }
}
/// Review of a3c3d64 (hard axes): on an inventory axis the limit is the
/// boundary of the feasible set. An action that would cross it is not
/// available at that node, the node keeps its value through the others,
/// and no node loses its support however many steps are taken.
#[test]
fn an_inventory_limit_restricts_the_actions_and_keeps_every_node() {
    let domain = Domain {
        axes: vec![vec![-2.0, -1.0, 0.0, 1.0, 2.0]],
        modes: 1,
        simplex_prefix: 0,
        maximum_nodes: 16,
    };
    let value = qvi::solve(&Inventory, &domain, &options(5.0, 0.01), None).unwrap();
    assert!(value.slices.len() > 400);
    for slice in &value.slices {
        assert!(slice.supported.iter().all(|s| *s), "t = {}", slice.time);
    }
    let start = value.slices.last().unwrap();
    // At the limit only "keep" is left; one lot below, "overreach" is gone.
    assert_eq!(start.policy[4], Choice::Wait("keep".into()));
    assert_ne!(start.policy[3], Choice::Wait("overreach".into()));
    // The limit node's value is the terminal one (nothing can happen).
    assert!((start.value[4] + 0.2).abs() < 1e-12, "{}", start.value[4]);
    // Online at the limit and next to it.
    let never = |_: &str| -> mm_core::Result<bool> { Ok(false) };
    let gate = qvi::Gate {
        baseline: "keep",
        value_bound: None,
        restricted: None,
        gated: None,
        increases_risk: &never,
    };
    for q in [-2.0, 0.0, 1.0, 2.0] {
        value
            .decide(&Inventory, 0.0, &finite_state(0, q), 0.1, &gate)
            .unwrap();
    }
}

/// Review of a3c3d64 (`ErrorBudget::covers` in the gate): where the exit
/// probability of the state exceeds the one the truncation term was
/// computed with, the term does not bound the error there and no new risk
/// is admitted, although the same post is admitted with a covering budget.
#[test]
fn a_state_the_truncation_term_does_not_cover_admits_no_new_risk() {
    let model = SlotByLevel;
    let domain = Domain {
        axes: vec![vec![0.4, 0.5]],
        modes: 4,
        simplex_prefix: 0,
        maximum_nodes: 64,
    };
    let solve_options = options(E_HORIZON, E_STEP);
    let no_risk = |_: &State, id: &str| -> mm_core::Result<bool> { Ok(id != "post_ask") };
    let value = qvi::solve(&model, &domain, &solve_options, None).unwrap();
    let restricted = qvi::solve(
        &qvi::Restricted {
            model: &model,
            admits: &no_risk,
        },
        &domain,
        &solve_options,
        Some(&value.slices.iter().map(|s| s.time).collect::<Vec<_>>()),
    )
    .unwrap();
    let (value_bound, restricted_bound) = (0.015, 0.015);
    let risk = |_: &State, id: &str| -> mm_core::Result<bool> { Ok(id == "post_ask") };
    let posts = |id: &str| -> mm_core::Result<bool> { Ok(id == "post_ask") };
    // P(t, x) = S·τ·(1/(10 − x)² + 1/(10 + x)²): about 0.2·S at τ = 10.
    let budget = |variance: f64| {
        let exit = qvi::ExitBound {
            end: E_HORIZON,
            amplitude: 1.0,
            probability: 1e-3,
            axes: vec![qvi::ExitAxis {
                axis: 0,
                lower: -10.0,
                upper: 10.0,
                drift_up: 0.0,
                drift_down: 0.0,
                variance,
                lower_sealed: false,
                upper_sealed: false,
                controlled: false,
            }],
        };
        ErrorBudget {
            state_truncation: Some(qvi::ErrorTerm {
                money: 1e-3,
                source: qvi::ErrorSource::TruncationExtension {
                    extended_axes: vec![0],
                    compared_points: 1,
                    observed_change: 0.0,
                    factor: 2.0,
                    exit: Some(exit),
                },
            }),
            ..ErrorBudget::unknown()
        }
    };
    let mut choices = Vec::new();
    for variance in [1e-4, 1.0] {
        let mut value = qvi::solve(&model, &domain, &solve_options, None).unwrap();
        value.error = budget(variance);
        value.error.validate().unwrap();
        let state = finite_state(0, 0.4);
        choices.push(value.error.covers(0.0, &state));
        let gated = qvi::solve(
            &qvi::Gated::new(
                &model,
                &value,
                &restricted,
                value_bound + restricted_bound,
                E_REVIEW,
                "keep",
                &risk,
            )
            .unwrap(),
            &domain,
            &solve_options,
            None,
        )
        .unwrap();
        let decision = value
            .decide(
                &model,
                0.0,
                &state,
                E_REVIEW,
                &qvi::Gate {
                    baseline: "keep",
                    value_bound: Some(value_bound),
                    restricted: Some((&restricted, restricted_bound)),
                    gated: Some(&gated),
                    increases_risk: &posts,
                },
            )
            .unwrap();
        choices.push(chosen(&decision) == "post_ask");
    }
    // Covered and posted with the small variance; neither with the large.
    assert_eq!(choices, vec![true, true, false, false]);
}
