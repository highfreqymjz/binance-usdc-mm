//! Fixed-continuation one-step improvement, paired Monte Carlo and sensitivity.
//! All candidates share a session endpoint and the same declared continuation.
use super::{
    Budget,
    numeric::Random,
    outcome::{Action, Predictor, State},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};
use trading_types::Result;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Policy {
    pub version: String,
    /// An explicit EXPERIMENT protocol, not a learned optimal lifetime.
    pub cancel_at_order_age: f64,
    pub cancel_after_partial: bool,
    pub session_end: f64,
    pub resolution_end: f64,
}
impl Policy {
    pub fn validate(&self, start: f64) -> Result<()> {
        if self.version.is_empty()
            || [
                self.cancel_at_order_age,
                self.session_end,
                self.resolution_end,
            ]
            .iter()
            .any(|v| !v.is_finite())
            || self.cancel_at_order_age <= 0.0
            || self.session_end <= start
            || self.resolution_end <= self.session_end
        {
            return Err("invalid fixed continuation protocol".into());
        }
        Ok(())
    }
    pub fn action(&self, s: &State) -> Action {
        if s.pending_commands > 0 {
            return Action::Keep;
        }
        if s.status.terminal() {
            if s.inventory != 0 {
                Action::Exit
            } else {
                Action::Wait
            }
        } else if s.time >= self.session_end
            || s.order_age >= self.cancel_at_order_age
            || (self.cancel_after_partial && s.status == super::outcome::Status::Partial)
        {
            if matches!(
                s.status,
                super::outcome::Status::Live
                    | super::outcome::Status::Partial
                    | super::outcome::Status::Unknown
            ) {
                Action::Cancel
            } else {
                Action::Keep
            }
        } else {
            Action::Keep
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Path {
    pub objective: f64,
    pub maximum_loss: f64,
    pub filled_lots: i64,
    pub first_fill: Option<f64>,
    pub last_fill: Option<f64>,
    pub terminal: State,
    pub events: usize,
}
/// One path of the fixed continuation. With `bounds` a drawn path value is
/// kept in [-F, U] (`control::PathBounds`): after every event the
/// executable value v = cash + close_value - initial wealth is checked and
/// the path ends at v once v <= -R (hard stop); a stopped value below -F
/// violates the declared range and fails the path (it is never clipped);
/// gains above U count as zero. One event can still take an undrawn path
/// below -F, down to the model's `Predictor::worst_path_loss`, which a
/// drawn path must respect.
#[allow(clippy::too_many_arguments)]
pub fn rollout(
    p: &dyn Predictor,
    initial: &State,
    first: &Action,
    policy: &Policy,
    seed: u64,
    cost: f64,
    protected: f64,
    bounds: Option<&super::control::PathBounds>,
    budget: &Budget,
) -> Result<Path> {
    let path = rollout_unbounded(
        p, initial, first, policy, seed, cost, protected, bounds, budget,
    )?;
    let Some(b) = bounds else {
        return Ok(path);
    };
    if path.objective.is_nan() || path.objective < -b.loss_floor_usdc {
        return Err("decision path ended below the declared loss floor".into());
    }
    if p.worst_path_loss(initial, policy.resolution_end, cost)
        .is_some_and(|l| l.is_nan() || path.objective < -l)
    {
        return Err("decision path ended below the model's declared worst path loss".into());
    }
    Ok(Path {
        objective: path.objective.min(b.gain_cap_usdc),
        ..path
    })
}
#[allow(clippy::too_many_arguments)]
fn rollout_unbounded(
    p: &dyn Predictor,
    initial: &State,
    first: &Action,
    policy: &Policy,
    seed: u64,
    cost: f64,
    protected: f64,
    bounds: Option<&super::control::PathBounds>,
    budget: &Budget,
) -> Result<Path> {
    budget.validate()?;
    if let Some(b) = bounds {
        b.validate()?;
    }
    initial.check_action(first)?;
    policy.validate(initial.time)?;
    if p.policy_version() != policy.version
        || !cost.is_finite()
        || cost < 0.0
        || !protected.is_finite()
    {
        return Err("continuation version/cost contract".into());
    }
    let mut rng = Random::new(seed);
    let mut s = initial.clone();
    let mut action = first.clone();
    let mut maximum_loss = (protected - s.cash - s.close_value).max(0.0);
    let mut fills = 0_i64;
    let mut first_fill = None;
    let mut last_fill = None;
    // Survival since the last applied event (or the rollout start, assumed
    // to be an event time). Predictor::sample draws the next boundary from
    // P(tau <= a + u | tau > a) = 1 - S(a+u)/S(a); passing 0 after surviving
    // a boundary would restart a non-exponential clock.
    let mut age = 0.0_f64;
    for events in 0..budget.events {
        if s.resolved() && matches!(action, Action::Wait | Action::Keep) {
            // Flat waiting still occupies the complete evaluation window.
            if s.time < policy.session_end {
                s.cash -= cost * (policy.session_end - s.time);
                s.time = policy.session_end;
            }
            maximum_loss = maximum_loss.max((protected - s.cash).max(0.0));
            return Ok(Path {
                objective: s.cash - initial.wealth(p.unit()),
                maximum_loss,
                filled_lots: fills,
                first_fill,
                last_fill,
                terminal: s,
                events,
            });
        }
        let event = p.sample(&s, &action, age, &mut rng)?;
        let mut deadline = policy.resolution_end;
        // session_end is a management boundary for resting orders (the policy
        // may cancel there). A Post is a command already sent: its
        // acknowledgement, fills or rejection evolve under the same kernel
        // (design 7: M_a u = r_send + u(Gamma_pending(S, a))), so its first
        // boundary is bounded only by resolution_end. Truncating it at
        // session_end discarded the draw and scored the path as Wait.
        if s.time < policy.session_end && !matches!(action, Action::Post { .. }) {
            deadline = deadline.min(policy.session_end);
        }
        if action == Action::Keep
            && s.order_age < policy.cancel_at_order_age
            && !s.status.terminal()
        {
            deadline = deadline.min(s.time + policy.cancel_at_order_age - s.order_age);
        }
        if s.time + event.elapsed > deadline {
            // Survival to a management boundary; the new action has its own
            // conditional kernel. Do not fabricate a cancel/fill at this time.
            let dt = deadline - s.time;
            s.cash -= cost * dt;
            s.time = deadline;
            s.order_age += dt;
            if deadline >= policy.resolution_end {
                return Err("decision_unidentified: unresolved tail beyond outcome support".into());
            }
            maximum_loss = maximum_loss.max((protected - s.cash - s.close_value).max(0.0));
            let next = policy.action(&s);
            if next == action {
                // The previously sampled event already has the correct law
                // conditional on survival to this boundary. Retain that draw;
                // resetting a non-exponential waiting clock biases the tail.
                let remaining = event.elapsed - dt;
                if s.time + remaining > policy.resolution_end {
                    return Err(
                        "decision_unidentified: unresolved tail beyond outcome support".into(),
                    );
                }
                let mut after = event.mark.apply(&s, &action, remaining, p.unit())?;
                after.cash -= cost * remaining;
                if event.mark.fill_lots > 0 {
                    fills = fills
                        .checked_add(event.mark.fill_lots)
                        .ok_or("fill overflow")?;
                    first_fill.get_or_insert(after.time);
                    last_fill = Some(after.time);
                }
                s = after;
            } else {
                age += dt;
                action = next;
                continue;
            }
        } else {
            let mut after = event.mark.apply(&s, &action, event.elapsed, p.unit())?;
            after.cash -= cost * event.elapsed;
            if event.mark.fill_lots > 0 {
                fills = fills
                    .checked_add(event.mark.fill_lots)
                    .ok_or("fill overflow")?;
                first_fill.get_or_insert(after.time);
                last_fill = Some(after.time);
            }
            s = after;
        }
        s.validate()?;
        age = 0.0;
        maximum_loss = maximum_loss.max((protected - s.cash - s.close_value).max(0.0));
        if let Some(b) = bounds {
            let value = s.cash + s.close_value - initial.wealth(p.unit());
            if value <= -b.stop_loss_usdc {
                return Ok(Path {
                    objective: value,
                    maximum_loss,
                    filled_lots: fills,
                    first_fill,
                    last_fill,
                    terminal: s,
                    events: events + 1,
                });
            }
        }
        action = policy.action(&s);
    }
    Err("outcome rollout event capacity exhausted with unresolved exposure".into())
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Estimate {
    pub mean: f64,
    pub standard_error: f64,
    pub samples: usize,
}
pub fn estimate(xs: &[f64]) -> Result<Estimate> {
    if xs.len() < 2 || xs.iter().any(|x| !x.is_finite()) {
        return Err("at least two finite independent replicate values required".into());
    }
    let n = xs.len() as f64;
    let mean = xs.iter().sum::<f64>() / n;
    let variance = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
    if !mean.is_finite() || !variance.is_finite() {
        return Err("estimate overflow".into());
    }
    Ok(Estimate {
        mean,
        standard_error: (variance / n).sqrt(),
        samples: xs.len(),
    })
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evaluation {
    pub value: Estimate,
    pub paired_improvement: Estimate,
    /// Paired differences candidate - baseline, one per seed.
    #[serde(default)]
    pub differences: Vec<f64>,
    pub expected_shortfall: f64,
    pub fill_distribution: BTreeMap<i64, f64>,
    pub first_fill_probability: f64,
    pub marginal_fill_probabilities: Vec<f64>,
    pub paths: Vec<Path>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub seeds: Vec<u64>,
    pub tail_alpha: f64,
    pub protected_wealth: f64,
    pub operating_cost_per_second: f64,
    /// Hard stop, loss floor and gain cap of every path (`rollout`).
    /// Required by `solve`, whose comparison needs a true range.
    #[serde(default)]
    pub path_bounds: Option<super::control::PathBounds>,
}
impl Settings {
    pub fn validate(&self) -> Result<()> {
        if self.seeds.len() < 2
            || self.seeds.iter().collect::<BTreeSet<_>>().len() != self.seeds.len()
            || !self.tail_alpha.is_finite()
            || !(0.0..1.0).contains(&self.tail_alpha)
            || !self.protected_wealth.is_finite()
            || !self.operating_cost_per_second.is_finite()
            || self.operating_cost_per_second < 0.0
        {
            return Err("invalid outcome Monte Carlo contract".into());
        }
        Ok(())
    }
}
pub fn evaluate(
    p: &dyn Predictor,
    s: &State,
    a: &Action,
    baseline: &Action,
    policy: &Policy,
    cfg: &Settings,
    budget: &Budget,
) -> Result<Evaluation> {
    cfg.validate()?;
    if cfg.seeds.len() > budget.states {
        return Err("outcome sample capacity exhausted".into());
    }
    p.validate()?;
    if s.time <= p.available_after() {
        return Err("model was not available at decision time".into());
    }
    let mut paths = Vec::new();
    let mut differences = Vec::new();
    let mut law = BTreeMap::new();
    for seed in &cfg.seeds {
        let candidate = rollout(
            p,
            s,
            a,
            policy,
            *seed,
            cfg.operating_cost_per_second,
            cfg.protected_wealth,
            cfg.path_bounds.as_ref(),
            budget,
        )?;
        let reference = rollout(
            p,
            s,
            baseline,
            policy,
            *seed,
            cfg.operating_cost_per_second,
            cfg.protected_wealth,
            cfg.path_bounds.as_ref(),
            budget,
        )?;
        differences.push(candidate.objective - reference.objective);
        *law.entry(candidate.filled_lots).or_insert(0.0) += 1.0 / cfg.seeds.len() as f64;
        paths.push(candidate);
    }
    let maximum = paths.iter().map(|p| p.filled_lots).max().unwrap_or(0);
    if maximum as u128 > budget.states as u128 {
        return Err("marginal fill output exceeds state capacity".into());
    }
    let marginal_fill_probabilities = (1..=maximum)
        .map(|k| paths.iter().filter(|p| p.filled_lots >= k).count() as f64 / paths.len() as f64)
        .collect();
    Ok(Evaluation {
        value: estimate(&paths.iter().map(|p| p.objective).collect::<Vec<_>>())?,
        paired_improvement: estimate(&differences)?,
        differences,
        expected_shortfall: crate::risk::expected_shortfall(
            &paths
                .iter()
                .map(|p| (p.maximum_loss, 1.0))
                .collect::<Vec<_>>(),
            cfg.tail_alpha,
        )?,
        first_fill_probability: 1.0 - law.get(&0).copied().unwrap_or(0.0),
        fill_distribution: law,
        marginal_fill_probabilities,
        paths,
    })
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub dependencies: super::mpc::Dependencies,
    pub expires_at: f64,
    pub policy: Policy,
    pub initial: State,
    pub baseline: Action,
    pub candidates: Vec<Action>,
    pub search: Settings,
    pub holdout: Settings,
    pub maximum_evaluations: usize,
    pub deadline_millis: u64,
    /// One-sided error probability delta of the paired comparison: a
    /// candidate is credited with the lower bound of its paired differences
    /// at level delta (`connected::tail_adjusted_lower_bound`: empirical
    /// Bernstein on the range F + U enforced by `path_bounds` on drawn
    /// paths, minus the Clopper-Pearson charge for undrawn paths down to
    /// the model's `Predictor::worst_path_loss`), not mean - k SE.
    pub error_probability: f64,
    pub minimum_improvement: f64,
    pub remaining_tail_budget: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Comparison {
    pub action: Action,
    pub by_model: Vec<Evaluation>,
    pub robust_lower_improvement: f64,
    pub rankings_disagree: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proposal {
    pub issued_at: f64,
    pub dependencies: super::mpc::Dependencies,
    pub expires_at: f64,
    pub model_hashes: Vec<String>,
    pub search_comparisons: Vec<SearchComparison>,
    pub statistical_error_bound: Option<f64>,
    pub structural_error_bound: Option<f64>,
    pub unseen_tail_error_bound: Option<f64>,
    pub model_versions: Vec<String>,
    pub policy_version: String,
    pub action: Action,
    pub comparisons: Vec<Comparison>,
    pub retained_baseline: bool,
    pub decision_unidentified: bool,
    pub excluded: Vec<(Action, String)>,
    pub search_complete: bool,
    pub search_gap: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchComparison {
    pub action: Action,
    pub robust_lower_improvement: f64,
    pub rankings_disagree: bool,
    pub values: Vec<Estimate>,
    pub paired_differences: Vec<Estimate>,
    pub expected_shortfalls: Vec<f64>,
    pub fill_distributions: Vec<BTreeMap<i64, f64>>,
}
impl Proposal {
    pub fn check_versions(
        &self,
        current: &super::mpc::Dependencies,
        model_hashes: &[String],
        policy: &str,
        now: f64,
    ) -> Result<()> {
        if !now.is_finite()
            || now < self.issued_at
            || now > self.expires_at
            || current != &self.dependencies
            || model_hashes != self.model_hashes
            || policy != self.policy_version
        {
            return Err("expired/stale outcome proposal".into());
        }
        Ok(())
    }
}
fn compare(
    models: &[&dyn Predictor],
    request: &Request,
    a: &Action,
    cfg: &Settings,
    budget: &Budget,
) -> Result<Comparison> {
    let mut by_model = Vec::new();
    let mut lower = f64::INFINITY;
    let mut positive = false;
    let mut negative = false;
    for m in models {
        let e = evaluate(
            *m,
            &request.initial,
            a,
            &request.baseline,
            &request.policy,
            cfg,
            budget,
        )?;
        if e.expected_shortfall > request.remaining_tail_budget {
            return Err("candidate exceeds modeled tail budget".into());
        }
        let d = &e.paired_improvement;
        positive |= d.mean > 0.0;
        negative |= d.mean < 0.0;
        // Distribution-free: no normal quantile, and a zero sample variance
        // certifies nothing (None counts as -infinity). The floor is
        // enforced on drawn paths only; undrawn ones reach -L_max
        // (`Predictor::worst_path_loss`), and without that bound nothing is
        // certified.
        let bounds = cfg
            .path_bounds
            .as_ref()
            .ok_or("comparison without enforced path bounds")?;
        let worst = m.worst_path_loss(
            &request.initial,
            request.policy.resolution_end,
            cfg.operating_cost_per_second,
        );
        let certified = match worst {
            Some(l) if l.is_finite() && l >= 0.0 => super::connected::tail_adjusted_lower_bound(
                &e.differences,
                bounds.difference_range(),
                (l - bounds.loss_floor_usdc).max(0.0),
                request.error_probability,
            )?,
            _ => None,
        };
        lower = lower.min(certified.unwrap_or(f64::NEG_INFINITY));
        by_model.push(e);
    }
    Ok(Comparison {
        action: a.clone(),
        by_model,
        robust_lower_improvement: lower,
        rankings_disagree: positive && negative,
    })
}
pub fn solve(models: &[&dyn Predictor], r: &Request, budget: &Budget) -> Result<Proposal> {
    budget.validate()?;
    r.search.validate()?;
    r.holdout.validate()?;
    if !r.expires_at.is_finite()
        || r.expires_at <= r.initial.time
        || models
            .iter()
            .any(|m| m.rules_version().is_some_and(|v| v != r.dependencies.rules))
        || models.is_empty()
        || r.candidates.is_empty()
        || r.candidates.len() > budget.states
        || r.maximum_evaluations == 0
        || r.deadline_millis == 0
        || [r.minimum_improvement, r.remaining_tail_budget]
            .iter()
            .any(|x| !x.is_finite() || *x < 0.0)
        || !(r.error_probability > 0.0 && r.error_probability < 1.0)
        || r.search.path_bounds.is_none()
        || r.holdout.path_bounds.is_none()
        || r.search.seeds.iter().any(|s| r.holdout.seeds.contains(s))
        || models
            .iter()
            .any(|m| m.policy_version() != r.policy.version || m.unit() != models[0].unit())
    {
        return Err("invalid one-step comparison contract".into());
    }
    // A model-risk failure of baseline goes to the independent safety owner.
    let baseline_comparison = compare(models, r, &r.baseline, &r.holdout, budget)?;
    let start = Instant::now();
    let mut best = r.baseline.clone();
    let mut best_value = 0.0;
    let mut excluded = Vec::new();
    let mut search_comparisons = Vec::new();
    let mut completed = true;
    let mut unidentified = false;
    for (i, a) in r.candidates.iter().enumerate() {
        if i >= r.maximum_evaluations
            || start.elapsed().as_millis() >= u128::from(r.deadline_millis)
        {
            completed = false;
            break;
        }
        match compare(models, r, a, &r.search, budget) {
            Ok(c) => {
                search_comparisons.push(SearchComparison {
                    action: c.action.clone(),
                    robust_lower_improvement: c.robust_lower_improvement,
                    rankings_disagree: c.rankings_disagree,
                    values: c.by_model.iter().map(|e| e.value.clone()).collect(),
                    paired_differences: c
                        .by_model
                        .iter()
                        .map(|e| e.paired_improvement.clone())
                        .collect(),
                    expected_shortfalls: c.by_model.iter().map(|e| e.expected_shortfall).collect(),
                    fill_distributions: c
                        .by_model
                        .iter()
                        .map(|e| e.fill_distribution.clone())
                        .collect(),
                });
                unidentified |= c.rankings_disagree;
                if c.robust_lower_improvement > best_value {
                    best_value = c.robust_lower_improvement;
                    best = a.clone();
                }
            }
            Err(e) => {
                unidentified = true;
                excluded.push((a.clone(), e));
            }
        }
    }
    let selected = match compare(models, r, &best, &r.holdout, budget) {
        Ok(c) => c,
        Err(e) => {
            excluded.push((best.clone(), e));
            unidentified = true;
            best = r.baseline.clone();
            baseline_comparison.clone()
        }
    };
    unidentified |= selected.rankings_disagree;
    let retained =
        selected.robust_lower_improvement <= r.minimum_improvement || selected.rankings_disagree;
    let mut comparisons = vec![selected];
    if retained && best != r.baseline {
        comparisons.push(baseline_comparison);
    }
    let search_gap = if completed && excluded.is_empty() {
        Some(0.0)
    } else {
        None
    };
    Ok(Proposal {
        issued_at: r.initial.time,
        dependencies: r.dependencies.clone(),
        expires_at: r.expires_at,
        model_hashes: models.iter().map(|m| m.fingerprint()).collect(),
        search_comparisons,
        statistical_error_bound: None,
        structural_error_bound: None,
        unseen_tail_error_bound: None,
        model_versions: models.iter().map(|m| m.version().to_owned()).collect(),
        policy_version: r.policy.version.clone(),
        action: if retained { r.baseline.clone() } else { best },
        comparisons,
        retained_baseline: retained,
        decision_unidentified: unidentified,
        excluded,
        search_complete: completed,
        search_gap,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::joint::outcome::{Boundary, Mark, Status};
    use std::cell::RefCell;

    /// Scripted predictor: Keep/Post survive `keep_elapsed`; Cancel resolves
    /// after 0.1. Records every (action, age) it is asked for.
    struct Scripted {
        keep_elapsed: f64,
        post_status: Status,
        calls: RefCell<Vec<(Action, f64)>>,
    }
    fn mark(status: Status) -> Mark {
        Mark {
            status,
            fill_lots: 0,
            fill_price: 0.0,
            fee: 0.0,
            exit_lots: 0,
            exit_price: 0.0,
            exit_fee: 0.0,
            other_cash: 0.0,
            mark_price: 100.0,
            close_value: 0.0,
            features: vec![],
            pending_commands: 0,
            unresolved_cash: false,
            reason: "scripted".into(),
        }
    }
    impl Predictor for Scripted {
        fn version(&self) -> &str {
            "m"
        }
        fn policy_version(&self) -> &str {
            "p"
        }
        fn unit(&self) -> f64 {
            1.0
        }
        fn sample(
            &self,
            state: &State,
            action: &Action,
            age: f64,
            _: &mut Random,
        ) -> Result<Boundary> {
            self.calls.borrow_mut().push((action.clone(), age));
            Ok(match action {
                Action::Cancel => Boundary {
                    elapsed: 0.1,
                    mark: mark(Status::Canceled),
                },
                Action::Post { .. } => Boundary {
                    elapsed: self.keep_elapsed,
                    mark: mark(self.post_status),
                },
                _ => Boundary {
                    elapsed: self.keep_elapsed,
                    mark: mark(state.status),
                },
            })
        }
    }
    fn state(status: Status, time: f64) -> State {
        let live = status != Status::Absent;
        State {
            symbol: "x".into(),
            time,
            status,
            side: if live { 1 } else { 0 },
            order_price: if live { 100 } else { 0 },
            order_lots: i64::from(live),
            remaining: i64::from(live),
            cumulative: 0,
            inventory: 0,
            cash: 0.0,
            mark_price: 100.0,
            close_value: 0.0,
            order_age: 0.0,
            pending_commands: 0,
            unresolved_cash: false,
            features: vec![],
        }
    }
    fn policy() -> Policy {
        Policy {
            version: "p".into(),
            cancel_at_order_age: 1.0,
            cancel_after_partial: false,
            session_end: 10.0,
            resolution_end: 20.0,
        }
    }
    fn budget() -> Budget {
        Budget {
            events: 100,
            states: 100,
            iterations: 10,
            tolerance: 1e-9,
        }
    }

    /// Predictor::sample's age is the survival since the previous applied
    /// event. After surviving the order-age boundary (1s) the market clock
    /// has age 1 when the new action (Cancel) is sampled:
    ///   P(tau <= a + u | tau > a) = 1 - S(a+u)/S(a),
    /// not the unconditional 1 - S(u) obtained by passing 0.
    #[test]
    fn resampling_after_a_boundary_keeps_the_survived_age() {
        let p = Scripted {
            keep_elapsed: 5.0,
            post_status: Status::Live,
            calls: RefCell::new(vec![]),
        };
        rollout(
            &p,
            &state(Status::Live, 0.0),
            &Action::Keep,
            &policy(),
            1,
            0.0,
            0.0,
            None,
            &budget(),
        )
        .unwrap();
        let calls = p.calls.borrow();
        assert_eq!(calls[0], (Action::Keep, 0.0));
        assert_eq!(calls[1], (Action::Cancel, 1.0));
    }

    /// A Post sent before session_end is in flight: its outcome must still be
    /// applied after session_end (design 7: M_a u = r_send + u(Gamma_pending)),
    /// and the session-end cancel then follows. Truncating it at session_end
    /// made the path identical to Wait.
    #[test]
    fn a_post_sent_before_session_end_is_not_discarded() {
        let p = Scripted {
            keep_elapsed: 0.2,
            post_status: Status::Live,
            calls: RefCell::new(vec![]),
        };
        let post = Action::Post {
            side: 1,
            price: 100,
            lots: 1,
        };
        let path = rollout(
            &p,
            &state(Status::Absent, 9.95),
            &post,
            &policy(),
            1,
            0.0,
            0.0,
            None,
            &budget(),
        )
        .unwrap();
        assert_eq!(path.terminal.status, Status::Canceled);
        assert!((path.terminal.time - 10.25).abs() < 1e-12);
    }

    /// Post resolves after 0.1 s as rejected with a cash gain of
    /// `gain + spread * u`, u ~ U(0, 1) from the path's stream.
    struct Gain {
        gain: f64,
        spread: f64,
    }
    impl Predictor for Gain {
        fn version(&self) -> &str {
            "m"
        }
        fn policy_version(&self) -> &str {
            "p"
        }
        fn unit(&self) -> f64 {
            1.0
        }
        fn sample(&self, _: &State, _: &Action, _: f64, rng: &mut Random) -> Result<Boundary> {
            let mut m = mark(Status::Rejected);
            m.other_cash = self.gain + self.spread * rng.uniform();
            Ok(Boundary {
                elapsed: 0.1,
                mark: m,
            })
        }
        /// One event adds at least min(gain, 0) in cash, then the flat wait
        /// pays the operating cost to the session end.
        fn worst_path_loss(&self, initial: &State, resolution_end: f64, cost: f64) -> Option<f64> {
            Some((-self.gain).max(0.0) + cost * (resolution_end - initial.time))
        }
    }
    fn bounded_request(seeds: u64) -> Request {
        let settings = |offset: u64| Settings {
            seeds: (1..=seeds).map(|k| k + offset).collect(),
            tail_alpha: 0.9,
            protected_wealth: 0.0,
            operating_cost_per_second: 0.0,
            path_bounds: Some(crate::joint::control::PathBounds {
                stop_loss_usdc: 1.0,
                loss_floor_usdc: 1.0,
                gain_cap_usdc: 1.0,
            }),
        };
        Request {
            dependencies: crate::joint::mpc::Dependencies {
                book: 0,
                private: 0,
                account: 0,
                rules: 0,
                model: 0,
                mandate: 0,
            },
            expires_at: 5.0,
            policy: policy(),
            initial: state(Status::Absent, 0.0),
            baseline: Action::Wait,
            candidates: vec![Action::Post {
                side: 1,
                price: 100,
                lots: 1,
            }],
            search: settings(0),
            holdout: settings(1_000_000),
            maximum_evaluations: 10,
            deadline_millis: 60_000,
            error_probability: 0.05,
            minimum_improvement: 0.0,
            remaining_tail_budget: 1.0,
        }
    }

    /// A gain identical on every path has zero sample variance: the old
    /// rule mean - k SE = 0.01 > 0 replaced the baseline whatever k. The
    /// distribution-free bound certifies nothing from a zero variance and
    /// the baseline is kept.
    #[test]
    fn zero_variance_paired_gain_does_not_replace_the_baseline() {
        let p = Gain {
            gain: 0.01,
            spread: 0.0,
        };
        let r = bounded_request(8);
        let proposal = solve(&[&p], &r, &budget()).unwrap();
        let d = &proposal.search_comparisons[0].paired_differences[0];
        assert!((d.mean - 0.01).abs() < 1e-12 && d.standard_error == 0.0);
        assert!(proposal.retained_baseline);
        assert_eq!(proposal.action, Action::Wait);
        assert_eq!(
            proposal.search_comparisons[0].robust_lower_improvement,
            f64::NEG_INFINITY
        );
    }

    /// With spread and enough paths the empirical Bernstein bound on the
    /// enforced range F + U = 2 is positive and the candidate is chosen:
    /// mean 0.55, S = 3000, delta = 0.05 give a bound of about 0.48.
    #[test]
    fn bounded_paired_gain_with_enough_paths_is_admitted() {
        let p = Gain {
            gain: 0.5,
            spread: 0.1,
        };
        let r = bounded_request(3000);
        let large = Budget {
            events: 100,
            states: 5000,
            iterations: 10,
            tolerance: 1e-9,
        };
        let proposal = solve(&[&p], &r, &large).unwrap();
        assert!(!proposal.retained_baseline);
        let lower = proposal.comparisons[0].robust_lower_improvement;
        assert!(lower > 0.4 && lower < 0.55, "{lower}");
    }

    /// Review counterexample for the enforced range (decision rollout): the
    /// floor check fails a drawn path below -F, but an undrawn one is never
    /// seen. Rare gains 0.5 + 0.1 u like Gain except that with probability
    /// p = 1.05e-4 one event loses 10 000, so E[d] = 0.55 - 1.05 < 0. Over the
    /// 6000 search and holdout seeds no loss is drawn here (probability
    /// exp(-0.63) = 0.53), and the Bernstein bound on F + U = 2 alone admitted
    /// it. The comparison must charge the declared worst path loss L_max
    /// beyond the floor (`connected::tail_adjusted_lower_bound`), and certify
    /// nothing when the predictor declares none.
    struct Rare {
        declared: Option<f64>,
    }
    impl Predictor for Rare {
        fn version(&self) -> &str {
            "m"
        }
        fn policy_version(&self) -> &str {
            "p"
        }
        fn unit(&self) -> f64 {
            1.0
        }
        fn sample(&self, _: &State, _: &Action, _: f64, rng: &mut Random) -> Result<Boundary> {
            let mut m = mark(Status::Rejected);
            let u = rng.uniform();
            m.other_cash = if u < 1.05e-4 {
                -10_000.0
            } else {
                0.5 + 0.1 * rng.uniform()
            };
            Ok(Boundary {
                elapsed: 0.1,
                mark: m,
            })
        }
        fn worst_path_loss(&self, _: &State, _: f64, _: f64) -> Option<f64> {
            self.declared
        }
    }
    #[test]
    fn a_rare_undrawn_loss_beyond_the_floor_does_not_win() {
        let r = bounded_request(3000);
        let large = Budget {
            events: 100,
            states: 5000,
            iterations: 10,
            tolerance: 1e-9,
        };
        for declared in [Some(10_000.0), None] {
            let p = Rare { declared };
            let proposal = solve(&[&p], &r, &large).unwrap();
            assert!(proposal.excluded.is_empty(), "a loss was drawn");
            assert!(proposal.retained_baseline, "{declared:?}");
            assert_eq!(proposal.action, Action::Wait);
        }
    }

    /// The hard stop ends a path at its executable value once it falls to
    /// -R, and a stopped value below the declared floor fails the path.
    #[test]
    fn hard_stop_and_floor_bound_decision_paths() {
        let p = Gain {
            gain: -0.5,
            spread: 0.0,
        };
        let post = Action::Post {
            side: 1,
            price: 100,
            lots: 1,
        };
        let bounds = |stop: f64, floor: f64| crate::joint::control::PathBounds {
            stop_loss_usdc: stop,
            loss_floor_usdc: floor,
            gain_cap_usdc: 1.0,
        };
        let run = |b: &crate::joint::control::PathBounds| {
            rollout(
                &p,
                &state(Status::Absent, 0.0),
                &post,
                &policy(),
                1,
                0.0,
                0.0,
                Some(b),
                &budget(),
            )
        };
        let path = run(&bounds(0.4, 1.0)).unwrap();
        assert_eq!(path.objective, -0.5);
        assert_eq!(path.events, 1);
        // Review supplement: the stop ends the path. With an operating cost
        // of 0.1/s the stopped path is worth -0.5 - 0.1 * 0.1 = -0.51;
        // continuing flat to the session end (t = 10) would cost another
        // 0.99 and end at -1.5, below the floor.
        let costly = rollout(
            &p,
            &state(Status::Absent, 0.0),
            &post,
            &policy(),
            1,
            0.1,
            0.0,
            Some(&bounds(0.4, 1.0)),
            &budget(),
        )
        .unwrap();
        assert!(
            (costly.objective + 0.51).abs() < 1e-12,
            "{}",
            costly.objective
        );
        assert_eq!(costly.terminal.time, 0.1);
        let e = run(&bounds(0.4, 0.45)).unwrap_err();
        assert!(e.contains("floor"), "{e}");
        // Gains above the cap count as zero.
        let p = Gain {
            gain: 3.0,
            spread: 0.0,
        };
        let path = rollout(
            &p,
            &state(Status::Absent, 0.0),
            &post,
            &policy(),
            1,
            0.0,
            0.0,
            Some(&bounds(0.4, 1.0)),
            &budget(),
        )
        .unwrap();
        assert_eq!(path.objective, 1.0);
    }
}
