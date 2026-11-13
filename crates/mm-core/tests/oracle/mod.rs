//! Independent reference solvers for small finite control problems
//! (acceptance item T06).
//!
//! Nothing in this module imports `mm_core`: no type, no mesh, no time
//! stepping and no interpolation is shared with `joint::qvi`. Each problem is
//! restated here from its plain parameters and solved by the most direct
//! method that can be checked by hand:
//!
//! - [`Finite`]: a fully observed continuous-time Markov decision problem on
//!   finitely many states with a finite horizon. The Bellman ODE
//!   `-dV/dt = max_a [r_a + Σ rate (reward + V(to) − V)]` is integrated
//!   backward with classical RK4 on a very fine step, and instantaneous
//!   interventions (`V = max(V, reward + V(to))`) are closed after every step
//!   by fixed-point iteration (no resource ordering is assumed).
//! - [`Belief`]: a two-hidden-state partially observed problem solved on a
//!   fine uniform grid of the posterior `p = P(hidden 0)`, the only
//!   information the controller has. Between events the posterior follows
//!   the point-process filter ODE (integrated with RK4 together with the
//!   log survival); an event moves it by Bayes' rule. The value is advanced
//!   by a semi-Lagrangian step along the exact characteristic with a
//!   trapezoidal (predictor–corrector) quadrature of the event term.
#![allow(dead_code)]

/// One observable event of a held action: rate, destination, reward.
#[derive(Debug, Clone)]
pub struct Jump {
    pub label: String,
    pub rate: f64,
    pub to: usize,
    pub reward: f64,
}
/// An action that is held over time (a "wait" with a given order set).
#[derive(Debug, Clone)]
pub struct Hold {
    pub id: String,
    /// Reward per second while held.
    pub running: f64,
    pub jumps: Vec<Jump>,
}
/// An instantaneous intervention: pay `reward` (negative = cost), move to `to`.
#[derive(Debug, Clone)]
pub struct Impulse {
    pub id: String,
    pub to: usize,
    pub reward: f64,
}
#[derive(Debug, Clone)]
pub struct Finite {
    pub terminal: Vec<f64>,
    pub holds: Vec<Vec<Hold>>,
    pub impulses: Vec<Vec<Impulse>>,
}
/// What a policy does in a state at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Hold(usize),
    Impulse(usize),
}
/// Values at the times `horizon − k·step`, k = 0..=steps (terminal first).
#[derive(Debug, Clone)]
pub struct FiniteSolution {
    pub horizon: f64,
    pub step: f64,
    pub values: Vec<Vec<f64>>,
}
fn generator(hold: &Hold, v: &[f64], m: usize) -> f64 {
    hold.running
        + hold
            .jumps
            .iter()
            .map(|j| j.rate * (j.reward + v[j.to] - v[m]))
            .sum::<f64>()
}
impl Finite {
    pub fn modes(&self) -> usize {
        self.terminal.len()
    }
    /// Backward-time derivative under the given choice of held action per
    /// state (`None` = best held action).
    fn rhs(&self, v: &[f64], choice: &dyn Fn(usize) -> Option<usize>) -> Vec<f64> {
        (0..self.modes())
            .map(|m| match choice(m) {
                Some(a) => generator(&self.holds[m][a], v, m),
                None => self.holds[m]
                    .iter()
                    .map(|h| generator(h, v, m))
                    .fold(f64::NEG_INFINITY, f64::max),
            })
            .collect()
    }
    fn rk4(&self, v: &[f64], h: f64, choice: &dyn Fn(usize) -> Option<usize>) -> Vec<f64> {
        let add = |a: &[f64], b: &[f64], f: f64| -> Vec<f64> {
            a.iter().zip(b).map(|(x, y)| x + f * y).collect()
        };
        let k1 = self.rhs(v, choice);
        let k2 = self.rhs(&add(v, &k1, h / 2.0), choice);
        let k3 = self.rhs(&add(v, &k2, h / 2.0), choice);
        let k4 = self.rhs(&add(v, &k3, h), choice);
        (0..v.len())
            .map(|i| v[i] + h * (k1[i] + 2.0 * k2[i] + 2.0 * k3[i] + k4[i]) / 6.0)
            .collect()
    }
    /// Same-instant intervention closure by fixed-point iteration. A cycle
    /// with a positive total reward would never settle; that panics.
    fn close(&self, v: &mut [f64]) {
        for _ in 0..=self.modes() + 1 {
            let mut changed = false;
            for m in 0..self.modes() {
                for i in &self.impulses[m] {
                    let candidate = i.reward + v[i.to];
                    if candidate > v[m] {
                        v[m] = candidate;
                        changed = true;
                    }
                }
            }
            if !changed {
                return;
            }
        }
        panic!("reference intervention closure does not settle (cycle)");
    }
    /// The optimal value with `steps` RK4 steps over `[0, horizon]`.
    pub fn solve(&self, horizon: f64, steps: usize) -> FiniteSolution {
        let h = horizon / steps as f64;
        let mut v = self.terminal.clone();
        let mut values = vec![v.clone()];
        for _ in 0..steps {
            v = self.rk4(&v, h, &|_| None);
            self.close(&mut v);
            values.push(v.clone());
        }
        FiniteSolution {
            horizon,
            step: h,
            values,
        }
    }
    /// The value of a given (time-dependent, Markov) policy.
    pub fn evaluate(
        &self,
        horizon: f64,
        steps: usize,
        policy: &dyn Fn(f64, usize) -> Act,
    ) -> FiniteSolution {
        let h = horizon / steps as f64;
        let mut v = self.terminal.clone();
        let mut values = vec![v.clone()];
        for k in 0..steps {
            // The step covers [t, t + h]; the policy is the one decided at t.
            let t = horizon - (k + 1) as f64 * h;
            let hold = |m: usize| match policy(t, m) {
                Act::Hold(a) => Some(a),
                // A state the policy leaves instantly: its continuation is
                // replaced below; any held action keeps the ODE defined.
                Act::Impulse(_) => Some(0),
            };
            v = self.rk4(&v, h, &hold);
            // Follow the policy's interventions until it holds.
            for _ in 0..=self.modes() + 1 {
                let before = v.clone();
                for m in 0..self.modes() {
                    if let Act::Impulse(i) = policy(t, m) {
                        let i = &self.impulses[m][i];
                        v[m] = i.reward + v[i.to];
                    }
                }
                if before == v {
                    break;
                }
            }
            values.push(v.clone());
        }
        FiniteSolution {
            horizon,
            step: h,
            values,
        }
    }
}
impl FiniteSolution {
    /// Value at time `t` (linear in time between reference steps).
    pub fn value(&self, t: f64, m: usize) -> f64 {
        let s = ((self.horizon - t) / self.step).clamp(0.0, (self.values.len() - 1) as f64);
        let k = (s.floor() as usize).min(self.values.len() - 2);
        let w = s - k as f64;
        (1.0 - w) * self.values[k][m] + w * self.values[k + 1][m]
    }
    /// Exact value of holding `hold` in state `m` from `t` until `t + d` or
    /// the first event (whichever comes first), then acting optimally (this
    /// solution's value). RK4 on a fine substep.
    pub fn hold_value(&self, hold: &Hold, m: usize, t: f64, d: f64) -> f64 {
        let n = (((d / self.step).ceil() as usize) * 4).max(16);
        let h = d / n as f64;
        let f = |tau: f64, w: f64| {
            hold.running
                + hold
                    .jumps
                    .iter()
                    .map(|j| j.rate * (j.reward + self.value(tau, j.to) - w))
                    .sum::<f64>()
        };
        let mut w = self.value(t + d, m);
        for i in 0..n {
            let tau = t + d - i as f64 * h;
            let k1 = f(tau, w);
            let k2 = f(tau - h / 2.0, w + h / 2.0 * k1);
            let k3 = f(tau - h / 2.0, w + h / 2.0 * k2);
            let k4 = f(tau - h, w + h * k3);
            w += h * (k1 + 2.0 * k2 + 2.0 * k3 + k4) / 6.0;
        }
        w
    }
}

/// One observable event of a belief action, by hidden state.
#[derive(Debug, Clone)]
pub struct BeliefEvent {
    pub label: String,
    pub rates: [f64; 2],
    pub rewards: [f64; 2],
}
#[derive(Debug, Clone)]
pub struct BeliefAction {
    pub id: String,
    /// Reward per second by hidden state.
    pub running: [f64; 2],
    pub events: Vec<BeliefEvent>,
}
/// Two hidden states; `p` is the posterior probability of hidden state 0.
#[derive(Debug, Clone)]
pub struct Belief {
    /// Hidden switching rates: [0 → 1, 1 → 0].
    pub switching: [f64; 2],
    pub actions: Vec<BeliefAction>,
    pub terminal: [f64; 2],
}
impl Belief {
    fn hazard(action: &BeliefAction, p: f64) -> f64 {
        action
            .events
            .iter()
            .map(|e| p * e.rates[0] + (1.0 - p) * e.rates[1])
            .sum()
    }
    /// Filter drift of p between events (no event observed).
    pub fn drift(&self, action: &BeliefAction, p: f64) -> f64 {
        let (h0, h1) = action
            .events
            .iter()
            .fold((0.0, 0.0), |(a, b), e| (a + e.rates[0], b + e.rates[1]));
        -self.switching[0] * p + self.switching[1] * (1.0 - p) + p * (1.0 - p) * (h1 - h0)
    }
    /// Posterior after an event (Bayes), with the event intensity and the
    /// expected reward intensity at p.
    fn event(e: &BeliefEvent, p: f64) -> Option<(f64, f64, f64)> {
        let intensity = p * e.rates[0] + (1.0 - p) * e.rates[1];
        if intensity <= 0.0 {
            return None;
        }
        let reward = p * e.rates[0] * e.rewards[0] + (1.0 - p) * e.rates[1] * e.rewards[1];
        Some((p * e.rates[0] / intensity, intensity, reward))
    }
    fn running(action: &BeliefAction, p: f64) -> f64 {
        p * action.running[0] + (1.0 - p) * action.running[1]
    }
    /// RK4 on (p, log survival) for duration h with no event.
    pub fn flow(&self, action: &BeliefAction, p: f64, h: f64) -> (f64, f64) {
        let f = |p: f64| (self.drift(action, p), -Self::hazard(action, p));
        let (a1, b1) = f(p);
        let (a2, b2) = f(p + h / 2.0 * a1);
        let (a3, b3) = f(p + h / 2.0 * a2);
        let (a4, b4) = f(p + h * a3);
        (
            (p + h * (a1 + 2.0 * a2 + 2.0 * a3 + a4) / 6.0).clamp(0.0, 1.0),
            h * (b1 + 2.0 * b2 + 2.0 * b3 + b4) / 6.0,
        )
    }
}
/// Linear interpolation on the uniform grid of [0, 1] with `cells` cells.
fn interpolate(values: &[f64], p: f64) -> f64 {
    let cells = values.len() - 1;
    let s = (p.clamp(0.0, 1.0)) * cells as f64;
    let k = (s.floor() as usize).min(cells - 1);
    let w = s - k as f64;
    (1.0 - w) * values[k] + w * values[k + 1]
}
/// Time-independent geometry of one action at one grid point.
struct Characteristic {
    /// Interpolation point after one step with no event, and survival.
    next: f64,
    survival: f64,
    /// Flow (running + event reward) intensity at the start and the end.
    reward_start: f64,
    reward_end: f64,
    /// (posterior after event, intensity) at the start and at the end.
    jumps_start: Vec<(f64, f64)>,
    jumps_end: Vec<(f64, f64)>,
}
#[derive(Debug, Clone)]
pub struct BeliefSolution {
    pub horizon: f64,
    pub step: f64,
    /// values[k] at time horizon − k·step on the uniform p grid.
    pub values: Vec<Vec<f64>>,
}
impl Belief {
    fn characteristics(&self, cells: usize, h: f64) -> Vec<Vec<Characteristic>> {
        let geometry = |action: &BeliefAction, p: f64| {
            let mut reward = Self::running(action, p);
            let mut jumps = Vec::new();
            for e in &action.events {
                if let Some((to, intensity, r)) = Self::event(e, p) {
                    reward += r;
                    jumps.push((to, intensity));
                }
            }
            (reward, jumps)
        };
        self.actions
            .iter()
            .map(|action| {
                (0..=cells)
                    .map(|j| {
                        let p = j as f64 / cells as f64;
                        let (next, log_survival) = self.flow(action, p, h);
                        let (reward_start, jumps_start) = geometry(action, p);
                        let (reward_end, jumps_end) = geometry(action, next);
                        Characteristic {
                            next,
                            survival: log_survival.exp(),
                            reward_start,
                            reward_end,
                            jumps_start,
                            jumps_end,
                        }
                    })
                    .collect()
            })
            .collect()
    }
    /// One backward step from `later` (time t + h) to time t with action
    /// choice `choose(j) -> Some(action)` or `None` for the best action.
    fn step(
        characteristics: &[Vec<Characteristic>],
        later: &[f64],
        h: f64,
        choose: &dyn Fn(usize) -> Option<usize>,
    ) -> Vec<f64> {
        let cells = later.len() - 1;
        let candidate = |a: usize, j: usize, now: &[f64]| {
            let c = &characteristics[a][j];
            let start = c.reward_start
                + c.jumps_start
                    .iter()
                    .map(|(to, i)| i * interpolate(now, *to))
                    .sum::<f64>();
            let end = c.reward_end
                + c.jumps_end
                    .iter()
                    .map(|(to, i)| i * interpolate(later, *to))
                    .sum::<f64>();
            c.survival * interpolate(later, c.next) + h / 2.0 * (start + c.survival * end)
        };
        let best = |j: usize, now: &[f64]| match choose(j) {
            Some(a) => candidate(a, j, now),
            None => (0..characteristics.len())
                .map(|a| candidate(a, j, now))
                .fold(f64::NEG_INFINITY, f64::max),
        };
        // Predictor: the event term at time t uses the later value.
        let predicted: Vec<f64> = (0..=cells).map(|j| best(j, later)).collect();
        (0..=cells).map(|j| best(j, &predicted)).collect()
    }
    fn backward(
        &self,
        horizon: f64,
        steps: usize,
        cells: usize,
        policy: Option<&dyn Fn(f64, f64) -> usize>,
    ) -> BeliefSolution {
        let h = horizon / steps as f64;
        let characteristics = self.characteristics(cells, h);
        let mut v: Vec<f64> = (0..=cells)
            .map(|j| {
                let p = j as f64 / cells as f64;
                p * self.terminal[0] + (1.0 - p) * self.terminal[1]
            })
            .collect();
        let mut values = vec![v.clone()];
        for k in 0..steps {
            let t = horizon - (k + 1) as f64 * h;
            v = match policy {
                None => Self::step(&characteristics, &v, h, &|_| None),
                Some(policy) => Self::step(&characteristics, &v, h, &|j| {
                    Some(policy(t, j as f64 / cells as f64))
                }),
            };
            values.push(v.clone());
        }
        BeliefSolution {
            horizon,
            step: h,
            values,
        }
    }
    pub fn solve(&self, horizon: f64, steps: usize, cells: usize) -> BeliefSolution {
        self.backward(horizon, steps, cells, None)
    }
    /// Value of the policy `policy(t, p) -> action index`.
    pub fn evaluate(
        &self,
        horizon: f64,
        steps: usize,
        cells: usize,
        policy: &dyn Fn(f64, f64) -> usize,
    ) -> BeliefSolution {
        self.backward(horizon, steps, cells, Some(policy))
    }
}
impl BeliefSolution {
    pub fn value(&self, t: f64, p: f64) -> f64 {
        let s = ((self.horizon - t) / self.step).clamp(0.0, (self.values.len() - 1) as f64);
        let k = (s.floor() as usize).min(self.values.len() - 2);
        let w = s - k as f64;
        (1.0 - w) * interpolate(&self.values[k], p) + w * interpolate(&self.values[k + 1], p)
    }
    /// Exact value of holding `action` from (t, p) until t + d or the first
    /// event, then acting optimally: integrated forward along the no-event
    /// characteristic (trapezoid on a fine substep).
    pub fn hold_value(&self, model: &Belief, action: &BeliefAction, t: f64, p: f64, d: f64) -> f64 {
        let n = (((d / self.step).ceil() as usize) * 8).max(64);
        let h = d / n as f64;
        let integrand = |tau: f64, q: f64, log_survival: f64| {
            let mut rate = Belief::running(action, q);
            for e in &action.events {
                if let Some((to, intensity, r)) = Belief::event(e, q) {
                    rate += r + intensity * self.value(tau, to);
                }
            }
            log_survival.exp() * rate
        };
        let (mut q, mut log_survival) = (p, 0.0);
        let mut total = 0.0;
        let mut previous = integrand(t, q, 0.0);
        for i in 0..n {
            let (next, dl) = model.flow(action, q, h);
            q = next;
            log_survival += dl;
            let current = integrand(t + (i + 1) as f64 * h, q, log_survival);
            total += h / 2.0 * (previous + current);
            previous = current;
        }
        total + log_survival.exp() * self.value(t + d, q)
    }
}
