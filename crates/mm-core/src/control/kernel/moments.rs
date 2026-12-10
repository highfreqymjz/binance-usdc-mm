//! The one signed block propagation of the joint generator (final design
//! §5.4; #407 A1), and the conditional fill economics T/C on its counting
//! extension.
//!
//! A signed block system couples a value u with its first-order companion
//! w through a block K that shares the generator's states:
//!
//!   u' = L u + b,         u(0) = u₀,
//!   w' = L w + K u + ∂b,  w(0) = w₀.
//!
//! K = L¹ (the rate-weighted X increments of the real marks, self-loops on
//! the diagonal; `JointRows::price_increment`) gives T/C:
//! g_k = E[1{F ≥ k}], w_k = E[ΔX·1{F ≥ k}] with b = ∂b = 0, u₀ = 1{F ≥ k},
//! w₀ = 0. K = ∂L with the reward derivative ∂b gives the first-order
//! sensitivity of a value to a parameter of the law (a window derivative).
//! A stopping-time endpoint — the first mark of a stopping set (a print or a
//! touch shift), or the horizon if earlier — is the same system on rows
//! built with a stopping rule (`StopRule`): stopping marks lead to
//! absorbing rows whose count is frozen, so no second recursion exists.
//!
//! Uniformization with Λ ≥ max departure, P = I + L/Λ (stochastic on the
//! available rows), block step u ← P u, w ← P w + (K/Λ) u, N ~ Poisson(Λs):
//!
//!   (u, w)(s) = Σ_n Pr(N = n) Bⁿ(u₀, w₀) + Λ⁻¹ Σ_n Pr(N > n) Bⁿ(b, ∂b),
//!
//! with the stable weights and tails of `value::PoissonTails` (the value
//! propagation's primitive). The block is not a stochastic kernel, so the
//! span tail of the value does not apply: with c = ‖K/Λ‖_∞ the companion
//! grows at most linearly, ‖w_n‖ ≤ ‖w_m‖ + (n − m)c‖u_m‖, and after the terms
//! below m, with J = (N − m)₊,
//!
//!   ‖Σ_{n≥m} p_n uₙ‖ ≤ Pr(N ≥ m)‖u_m‖,
//!   ‖Σ_{n≥m} p_n wₙ‖ ≤ Pr(N ≥ m)‖w_m‖ + c‖u_m‖ E[J],
//!   ‖Λ⁻¹Σ_{n≥m} Pr(N > n) uₙᶠ‖ ≤ ‖u_mᶠ‖ E[J]/Λ,
//!   ‖Λ⁻¹Σ_{n≥m} Pr(N > n) wₙᶠ‖ ≤ (‖w_mᶠ‖ E[J] + c‖u_mᶠ‖ E[J(J − 1)]/2)/Λ.
//!
//! The value and companion errors are budgeted apart; accumulated rounding
//! above a budget is Unknown, never a false certificate. A row that is not
//! built, or that reaches one through L or K, has no value. Only the
//! requested columns are computed.

use super::generator::{Coupling, JointRows, Representatives, RowStatus, TiltCoupling};
#[cfg(test)]
use super::generator::Counting;
use crate::Result;
use crate::control::inventory::{SolverWork, reserve_solver_items};
use crate::control::value::{PoissonTails, poisson_pmf};

const EPS: f64 = f64::EPSILON;

/// One signed block system on one frozen generator (module doc).
pub(crate) struct SignedBlock<'a> {
    pub rows: &'a JointRows,
    /// K: L¹, or ∂L; its own CSR pattern over the same rows.
    pub coupling: &'a Coupling,
    /// u₀ and w₀, per column, per row.
    pub start: &'a [Vec<f64>],
    pub start_companion: &'a [Vec<f64>],
    /// b and ∂b per column, per row (None: zero).
    pub forcing: Option<&'a [Vec<f64>]>,
    pub forcing_companion: Option<&'a [Vec<f64>]>,
    pub seconds: f64,
    /// Sup-norm budgets of u and of w (in their own units).
    pub value_budget: f64,
    pub companion_budget: f64,
    /// Without forcing: the start distribution (row, mass) and the value
    /// columns whose uniformized steps to record (`Trace`).
    pub trace: Option<TraceRequest<'a>>,
}

/// The value columns of an unforced system whose uniformized steps are
/// recorded, read at the start distribution `start` (row, mass).
#[derive(Clone, Copy)]
pub(crate) struct TraceRequest<'a> {
    pub start: &'a [(usize, f64)],
    pub columns: &'a [usize],
}

/// The uniformized steps of a value column at a start distribution π:
/// with Λ the uniformization rate, `steps[n]` = π Pⁿ u₀, so the column's
/// value at any horizon t up to the solved one is Σ_n Pois(n; Λt) steps[n]
/// (the steps the solve took; the Poisson mass past them at Λt is at most
/// that at the solved horizon).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Trace {
    pub rate: f64,
    /// Per requested column, per step.
    pub steps: Vec<Vec<f64>>,
}

/// u(s) and w(s) per column, per row, with sup-norm error bounds.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SignedBlockValue {
    pub available: Vec<bool>,
    pub value: Vec<Vec<f64>>,
    pub companion: Vec<Vec<f64>>,
    pub value_error: f64,
    pub companion_error: f64,
    pub trace: Option<Trace>,
}

fn record(trace: &mut Option<Trace>, request: Option<TraceRequest<'_>>, u: &[Vec<f64>], work: &mut dyn SolverWork) -> Result<()> {
    let (Some(trace), Some(request)) = (trace.as_mut(), request) else { return Ok(()) };
    reserve_solver_items::<f64>(work, request.columns.len())?;
    for (steps, &column) in trace.steps.iter_mut().zip(request.columns) {
        let values = u.get(column).ok_or("trace column outside the system")?;
        steps.push(request.start.iter().map(|&(row, mass)| mass * values.get(row).copied().unwrap_or(0.0)).sum());
    }
    Ok(())
}

fn sup(columns: &[Vec<f64>], available: &[bool]) -> f64 {
    columns.iter().flat_map(|column| column.iter().zip(available).filter(|(_, a)| **a).map(|(v, _)| v.abs()))
        .fold(0.0, f64::max)
}

/// Rows with a value: built, and reaching only such rows through L or K.
fn closed_available(rows: &JointRows, coupling: &Coupling) -> Vec<bool> {
    let n = rows.len();
    let mut available: Vec<bool> = rows.status.iter().map(|status| *status == RowStatus::Built).collect();
    loop {
        let mut changed = false;
        for i in 0..n {
            if available[i] && (rows.column[rows.row_start[i]..rows.row_start[i + 1]].iter()
                .chain(&coupling.column[coupling.row_start[i]..coupling.row_start[i + 1]]).any(|&j| !available[j]))
            {
                available[i] = false;
                changed = true;
            }
        }
        if !changed {
            return available;
        }
    }
}

/// out = K v over the available rows; returns the rounding bound.
fn couple(coupling: &Coupling, available: &[bool], vector: &[f64], out: &mut [f64]) -> f64 {
    let mut rounding = 0.0_f64;
    for i in 0..out.len() {
        if !available[i] {
            out[i] = 0.0;
            continue;
        }
        let mut sum = coupling.diagonal[i] * vector[i];
        let mut magnitude = sum.abs();
        for entry in coupling.row_start[i]..coupling.row_start[i + 1] {
            let term = coupling.value[entry] * vector[coupling.column[entry]];
            sum += term;
            magnitude += term.abs();
        }
        out[i] = sum;
        rounding = rounding.max((coupling.row_start[i + 1] - coupling.row_start[i] + 2) as f64 * EPS * magnitude);
    }
    rounding
}

/// One block step on every column: w ← P w + (K/Λ) u, then u ← P u.
/// Returns the rounding bounds (u, w) of the step.
fn step(
    rows: &JointRows, coupling: &Coupling, available: &[bool], lambda: f64,
    u: &mut [Vec<f64>], w: &mut [Vec<f64>], scratch: &mut [f64],
) -> (f64, f64) {
    let n = rows.len();
    let row_len = (0..n).map(|i| rows.row_start[i + 1] - rows.row_start[i]).max().unwrap_or(0) as f64;
    let (mut step_u, mut step_w) = (0.0_f64, 0.0_f64);
    for (u, w) in u.iter_mut().zip(w.iter_mut()) {
        step_w = step_w.max(couple(coupling, available, u, scratch) / lambda);
        let mut next_u = vec![0.0; n];
        let mut next_w = vec![0.0; n];
        for i in (0..n).filter(|&i| available[i]) {
            // 1 + L_ii/Λ ≥ 0 exactly; rounding below zero is clamped and
            // the clamp is within the step's rounding bound.
            let keep = (1.0 + rows.diagonal[i] / lambda).max(0.0);
            let (mut sum_u, mut sum_w) = (keep * u[i], keep * w[i]);
            let (mut magnitude_u, mut magnitude_w) = (sum_u.abs(), sum_w.abs());
            for entry in rows.row_start[i]..rows.row_start[i + 1] {
                let weight = rows.rate[entry] / lambda;
                let j = rows.column[entry];
                sum_u += weight * u[j];
                sum_w += weight * w[j];
                magnitude_u += (weight * u[j]).abs();
                magnitude_w += (weight * w[j]).abs();
            }
            next_u[i] = sum_u;
            next_w[i] = sum_w + scratch[i] / lambda;
            step_u = step_u.max((row_len + 3.0) * EPS * magnitude_u);
            step_w = step_w.max((row_len + 4.0) * EPS * (magnitude_w + scratch[i].abs() / lambda));
        }
        *u = next_u;
        *w = next_w;
    }
    (step_u, step_w)
}

/// Propagate one signed block system (module doc).
pub(crate) fn signed_block(block: &SignedBlock<'_>, work: &mut dyn SolverWork) -> Result<SignedBlockValue> {
    let rows = block.rows;
    rows.validate()?;
    let n = rows.len();
    let coupling = block.coupling;
    let columns = block.start.len();
    let shaped = |table: &[Vec<f64>]| table.len() == columns && table.iter().all(|column| column.len() == n && column.iter().all(|v| v.is_finite()));
    if columns == 0 || !shaped(block.start) || !shaped(block.start_companion)
        || block.forcing.is_some_and(|table| !shaped(table)) || block.forcing_companion.is_some_and(|table| !shaped(table))
        || coupling.row_start.len() != n + 1 || coupling.diagonal.len() != n || coupling.column.len() != coupling.value.len()
        || coupling.row_start.last() != Some(&coupling.column.len()) || coupling.column.iter().any(|&j| j >= n)
        || coupling.value.iter().chain(&coupling.diagonal).any(|v| !v.is_finite())
        || !(block.seconds.is_finite() && block.seconds >= 0.0)
        || !(block.value_budget.is_finite() && block.value_budget > 0.0)
        || !(block.companion_budget.is_finite() && block.companion_budget > 0.0)
    {
        return Err("invalid signed block system".into());
    }
    let available = closed_available(rows, coupling);
    reserve_solver_items::<f64>(work, n.checked_mul(columns).and_then(|size| size.checked_mul(10)).ok_or("signed block size overflow")?)?;
    let zeros = vec![vec![0.0; n]; columns];
    let forcing = block.forcing.unwrap_or(&zeros);
    let forcing_companion = block.forcing_companion.unwrap_or(&zeros);
    let masked = |table: &[Vec<f64>]| -> Vec<Vec<f64>> {
        table.iter().map(|column| column.iter().zip(&available).map(|(v, a)| if *a { *v } else { 0.0 }).collect()).collect()
    };
    let (mut u, mut w) = (masked(block.start), masked(block.start_companion));
    let (mut fu, mut fw) = (masked(forcing), masked(forcing_companion));
    let c_norm = (0..n).filter(|&i| available[i]).map(|i| {
        coupling.diagonal[i].abs() + coupling.value[coupling.row_start[i]..coupling.row_start[i + 1]].iter().map(|v| v.abs()).sum::<f64>()
    }).fold(0.0, f64::max);
    let lambda = (0..n).filter(|&i| available[i]).map(|i| -rows.diagonal[i]).fold(0.0, f64::max);
    let s = block.seconds;
    let mut scratch = vec![0.0; n];
    if lambda == 0.0 || s == 0.0 {
        // L = 0 on the available rows: u = u₀ + s b, w = w₀ + s(K u₀ + ∂b) + s²/2 K b.
        let (mut value, mut companion) = (u.clone(), w.clone());
        let mut rounding = 0.0_f64;
        for k in 0..columns {
            rounding = rounding.max(couple(coupling, &available, &u[k], &mut scratch));
            let ku = scratch.clone();
            rounding = rounding.max(couple(coupling, &available, &fu[k], &mut scratch));
            for i in 0..n {
                value[k][i] += s * fu[k][i];
                companion[k][i] += s * (ku[i] + fw[k][i]) + s * s / 2.0 * scratch[i];
            }
        }
        let value_error = 4.0 * EPS * (sup(&value, &available) + s * sup(&fu, &available));
        let companion_error = (s + s * s / 2.0) * rounding + 8.0 * EPS * sup(&companion, &available);
        if value_error > block.value_budget || companion_error > block.companion_budget {
            return Err("Unknown: the signed block did not meet its numerical resolution".into());
        }
        let mut trace = block.trace.map(|request| Trace { rate: 0.0, steps: vec![Vec::new(); request.columns.len()] });
        record(&mut trace, block.trace, &u, work)?;
        return Ok(SignedBlockValue { available, value, companion, value_error, companion_error, trace });
    }
    let x = lambda * s;
    let c = c_norm / lambda;
    let mut tails = PoissonTails::new(x)?;
    let mut value = vec![vec![0.0; n]; columns];
    let mut companion = vec![vec![0.0; n]; columns];
    if block.trace.is_some() && block.forcing.is_some() {
        return Err("a trace reads an unforced system".into());
    }
    let mut trace = block.trace.map(|request| Trace { rate: lambda, steps: vec![Vec::new(); request.columns.len()] });
    // Iterate rounding sup bounds of the four sequences and of the sums.
    let (mut iu, mut iw, mut ifu, mut ifw) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    let (mut sum_u, mut sum_w) = (0.0_f64, 0.0_f64);
    let mut m = 0u64;
    loop {
        let tail = tails.advance()?;
        let (p, p_relative) = poisson_pmf(m, x);
        let at_least = tail.survival + tail.survival_error + p * (1.0 + p_relative);
        let (nu, nw, nfu, nfw) = (sup(&u, &available), sup(&w, &available), sup(&fu, &available), sup(&fw, &available));
        let value_tail = at_least * nu + nfu * tail.m1_upper() / lambda;
        let companion_tail = at_least * nw + c * nu * tail.m1_upper()
            + (nfw * tail.m1_upper() + c * nfu * tail.m2_upper() / 2.0) / lambda;
        let value_error = (value_tail + sum_u) * (1.0 + 4.0 * EPS);
        let companion_error = (companion_tail + sum_w) * (1.0 + 4.0 * EPS);
        if value_error <= block.value_budget && companion_error <= block.companion_budget {
            return Ok(SignedBlockValue { available, value, companion, value_error, companion_error, trace });
        }
        if sum_u * (1.0 + 4.0 * EPS) > block.value_budget || sum_w * (1.0 + 4.0 * EPS) > block.companion_budget {
            return Err("Unknown: the signed block did not meet its numerical resolution".into());
        }
        work.charge((rows.column.len() + coupling.column.len() + n).saturating_mul(4 * columns))?;
        let q = tail.survival / lambda;
        let q_error = tail.survival_error / lambda + 2.0 * EPS * q;
        record(&mut trace, block.trace, &u, work)?;
        for k in 0..columns {
            for i in 0..n {
                value[k][i] += p * u[k][i] + q * fu[k][i];
                companion[k][i] += p * w[k][i] + q * fw[k][i];
            }
        }
        sum_u += p * (iu + (p_relative + 2.0 * EPS) * nu) + q * ifu + q_error * nfu;
        sum_w += p * (iw + (p_relative + 2.0 * EPS) * nw) + q * ifw + q_error * nfw;
        let (su, sw) = step(rows, coupling, &available, lambda, &mut u, &mut w, &mut scratch);
        let (sfu, sfw) = step(rows, coupling, &available, lambda, &mut fu, &mut fw, &mut scratch);
        // P is non-expansive; K/Λ multiplies a u error by at most c.
        iw = iw + c * iu + sw;
        iu += su;
        ifw = ifw + c * ifu + sfw;
        ifu += sfu;
        m = m.checked_add(1).ok_or("signed block iteration overflow")?;
    }
}

/// The tilt response chain (final design §5.4, the tilted generator
/// derivative of C): with u = e^{sL}f, w = E[ΔX f] (coupling L¹), and per
/// requested tilt side r the couplings D_r = ∂L/∂θ_r and E_r = ∂L¹/∂θ_r,
///   ∂u_r' = L ∂u_r + D_r u,
///   ∂w_r' = L ∂w_r + D_r w + E_r u + L¹ ∂u_r,
/// all from ∂u_r(0) = w(0) = ∂w_r(0) = 0. The block lower-triangular system
/// is uniformized as one: e^{sA} = Σ Poisson(Λs, n)(I + A/Λ)^n with the
/// diagonal block P = I + L/Λ and the couplings divided by Λ.
pub(crate) struct SignedChain<'a> {
    pub rows: &'a JointRows,
    /// L¹ (`JointRows::price_increment`).
    pub price: &'a Coupling,
    /// Per response: (∂L, ∂L¹) (`JointRows::tilt_response`).
    pub responses: &'a [&'a TiltCoupling],
    /// u₀ per column, per row (the counted functionals).
    pub start: &'a [Vec<f64>],
    pub seconds: f64,
    /// Sup-norm budgets of u, ∂u, w, ∂w (their own units); +∞ for a level
    /// no caller reads (its error still enters the levels that read it).
    pub budgets: [f64; 4],
    /// The value columns whose uniformized steps to record (`Trace`).
    pub trace: Option<TraceRequest<'a>>,
}

/// u, w and, per response, ∂u and ∂w at s, per column, per row, with
/// sup-norm error bounds (u, ∂u, w, ∂w; the response bounds the largest
/// over the responses).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SignedChainValue {
    pub available: Vec<bool>,
    pub value: Vec<Vec<f64>>,
    pub companion: Vec<Vec<f64>>,
    /// [response][column][row].
    pub value_response: Vec<Vec<Vec<f64>>>,
    pub companion_response: Vec<Vec<Vec<f64>>>,
    pub errors: [f64; 4],
    pub trace: Option<Trace>,
}

fn coupling_norm(coupling: &Coupling, available: &[bool]) -> f64 {
    (0..available.len()).filter(|&i| available[i]).map(|i| {
        coupling.diagonal[i].abs() + coupling.value[coupling.row_start[i]..coupling.row_start[i + 1]].iter().map(|v| v.abs()).sum::<f64>()
    }).fold(0.0, f64::max)
}

fn coupling_shaped(coupling: &Coupling, n: usize) -> bool {
    coupling.row_start.len() == n + 1 && coupling.diagonal.len() == n && coupling.column.len() == coupling.value.len()
        && coupling.row_start.last() == Some(&coupling.column.len()) && coupling.column.iter().all(|&j| j < n)
        && coupling.value.iter().chain(&coupling.diagonal).all(|v| v.is_finite())
}

/// next = P v + extra / Λ on the available rows; returns its rounding bound
/// (`extra` carries its own rounding, added by the caller).
fn diffuse(rows: &JointRows, available: &[bool], lambda: f64, row_len: f64, v: &[f64], extra: &[f64], next: &mut [f64]) -> f64 {
    let mut rounding = 0.0_f64;
    for i in 0..next.len() {
        if !available[i] {
            next[i] = 0.0;
            continue;
        }
        let keep = (1.0 + rows.diagonal[i] / lambda).max(0.0);
        let mut sum = keep * v[i];
        let mut magnitude = sum.abs();
        for entry in rows.row_start[i]..rows.row_start[i + 1] {
            let term = rows.rate[entry] / lambda * v[rows.column[entry]];
            sum += term;
            magnitude += term.abs();
        }
        next[i] = sum + extra[i] / lambda;
        rounding = rounding.max((row_len + 4.0) * EPS * (magnitude + extra[i].abs() / lambda));
    }
    rounding
}

/// Propagate one tilt response chain (`SignedChain`).
pub(crate) fn signed_chain(chain: &SignedChain<'_>, work: &mut dyn SolverWork) -> Result<SignedChainValue> {
    let rows = chain.rows;
    rows.validate()?;
    let n = rows.len();
    let columns = chain.start.len();
    let r = chain.responses.len();
    if columns == 0 || r == 0 || chain.start.iter().any(|column| column.len() != n || column.iter().any(|v| !v.is_finite()))
        || !coupling_shaped(chain.price, n)
        || chain.responses.iter().any(|response| !coupling_shaped(&response.rate, n) || !coupling_shaped(&response.increment, n))
        || !(chain.seconds.is_finite() && chain.seconds >= 0.0)
        || chain.budgets.iter().any(|budget| !(*budget > 0.0))
    {
        return Err("invalid signed chain".into());
    }
    // Rows with a value: built, reaching only such rows through L or any
    // coupling of the chain.
    let mut available = closed_available(rows, chain.price);
    for response in chain.responses {
        for coupling in [&response.rate, &response.increment] {
            let reach = closed_available(rows, coupling);
            for (a, b) in available.iter_mut().zip(reach) {
                *a &= b;
            }
        }
    }
    loop {
        let mut changed = false;
        for i in 0..n {
            let couplings = std::iter::once(chain.price).chain(chain.responses.iter().flat_map(|response| [&response.rate, &response.increment]));
            if available[i] && (rows.column[rows.row_start[i]..rows.row_start[i + 1]].iter().any(|&j| !available[j])
                || couplings.clone().any(|coupling| coupling.column[coupling.row_start[i]..coupling.row_start[i + 1]].iter().any(|&j| !available[j])))
            {
                available[i] = false;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // Vectors: u, w; per response ∂u, ∂w; their sums; scratch.
    let vectors = (2 + 2 * r).checked_mul(2).and_then(|count| count.checked_add(6)).ok_or("signed chain size overflow")?;
    reserve_solver_items::<f64>(work, n.checked_mul(columns).and_then(|size| size.checked_mul(vectors)).ok_or("signed chain size overflow")?)?;
    let masked: Vec<Vec<f64>> = chain.start.iter()
        .map(|column| column.iter().zip(&available).map(|(v, a)| if *a { *v } else { 0.0 }).collect()).collect();
    let zero = || vec![vec![0.0; n]; columns];
    let s = chain.seconds;
    let lambda = (0..n).filter(|&i| available[i]).map(|i| -rows.diagonal[i]).fold(0.0, f64::max);
    let c = coupling_norm(chain.price, &available);
    let d: Vec<f64> = chain.responses.iter().map(|response| coupling_norm(&response.rate, &available)).collect();
    let e: Vec<f64> = chain.responses.iter().map(|response| coupling_norm(&response.increment, &available)).collect();
    let mut scratch = [vec![0.0; n], vec![0.0; n], vec![0.0; n], vec![0.0; n]];
    if lambda == 0.0 || s == 0.0 {
        // L = 0 on the available rows: ∂u = s D u₀, w = s K u₀,
        // ∂w = s E u₀ + s²/2 (D K u₀ + K D u₀).
        let mut value_response = vec![zero(); r];
        let mut companion_response = vec![zero(); r];
        let mut companion = zero();
        let mut rounding = [0.0_f64; 4];
        for k in 0..columns {
            let [ku, dku, kdu, eu] = &mut scratch;
            rounding[2] = rounding[2].max(couple(chain.price, &available, &masked[k], ku));
            for i in 0..n {
                companion[k][i] = s * ku[i];
            }
            for (index, response) in chain.responses.iter().enumerate() {
                let mut du = vec![0.0; n];
                let du_rounding = couple(&response.rate, &available, &masked[k], &mut du);
                rounding[1] = rounding[1].max(du_rounding);
                let dk_rounding = couple(&response.rate, &available, ku, dku);
                let kd_rounding = couple(chain.price, &available, &du, kdu);
                let e_rounding = couple(&response.increment, &available, &masked[k], eu);
                rounding[3] = rounding[3].max(e_rounding + (dk_rounding + kd_rounding + d[index] * rounding[2] + c * du_rounding) * s / 2.0);
                for i in 0..n {
                    value_response[index][k][i] = s * du[i];
                    companion_response[index][k][i] = s * eu[i] + s * s / 2.0 * (dku[i] + kdu[i]);
                }
            }
        }
        let errors = [
            0.0,
            s * rounding[1] + 4.0 * EPS * value_response.iter().map(|table| sup(table, &available)).fold(0.0, f64::max),
            s * rounding[2] + 4.0 * EPS * sup(&companion, &available),
            s * rounding[3] + 8.0 * EPS * companion_response.iter().map(|table| sup(table, &available)).fold(0.0, f64::max),
        ];
        if errors.iter().zip(&chain.budgets).any(|(error, budget)| error > budget) {
            return Err("Unknown: the signed chain did not meet its numerical resolution".into());
        }
        let mut trace = chain.trace.map(|request| Trace { rate: 0.0, steps: vec![Vec::new(); request.columns.len()] });
        record(&mut trace, chain.trace, &masked, work)?;
        return Ok(SignedChainValue { available, value: masked, companion, value_response, companion_response, errors, trace });
    }
    let x = lambda * s;
    let (c, d, e): (f64, Vec<f64>, Vec<f64>) = (c / lambda, d.iter().map(|v| v / lambda).collect(), e.iter().map(|v| v / lambda).collect());
    let row_len = (0..n).map(|i| rows.row_start[i + 1] - rows.row_start[i]).max().unwrap_or(0) as f64;
    let mut tails = PoissonTails::new(x)?;
    let mut trace = chain.trace.map(|request| Trace { rate: lambda, steps: vec![Vec::new(); request.columns.len()] });
    let mut u = masked;
    let mut w = zero();
    let mut du = vec![zero(); r];
    let mut dw = vec![zero(); r];
    let mut value = zero();
    let mut companion = zero();
    let mut value_response = vec![zero(); r];
    let mut companion_response = vec![zero(); r];
    // Rounding sup bounds of the sequences, and of the sums.
    let (mut iu, mut iw) = (0.0_f64, 0.0_f64);
    let (mut idu, mut idw) = (vec![0.0_f64; r], vec![0.0_f64; r]);
    let (mut sum_u, mut sum_w) = (0.0_f64, 0.0_f64);
    let (mut sum_du, mut sum_dw) = (vec![0.0_f64; r], vec![0.0_f64; r]);
    let largest = |values: &[f64]| values.iter().copied().fold(0.0, f64::max);
    let mut m = 0u64;
    loop {
        let tail = tails.advance()?;
        let (p, p_relative) = poisson_pmf(m, x);
        let at_least = tail.survival + tail.survival_error + p * (1.0 + p_relative);
        let (m1, m2) = (tail.m1_upper(), tail.m2_upper());
        let nu = sup(&u, &available);
        let nw = sup(&w, &available);
        let ndu: Vec<f64> = du.iter().map(|table| sup(table, &available)).collect();
        let ndw: Vec<f64> = dw.iter().map(|table| sup(table, &available)).collect();
        // From m on: ‖w_j‖ ≤ ‖w_m‖ + (j−m)c‖u_m‖; ‖∂u_j‖ ≤ ‖∂u_m‖ +
        // (j−m)d‖u_m‖; ‖∂w_j‖ ≤ ‖∂w_m‖ + (j−m)(d‖w_m‖ + e‖u_m‖ + c‖∂u_m‖)
        // + (j−m)(j−m−1)·cd‖u_m‖ (all in units of Λ).
        let tails_of = [
            at_least * nu,
            largest(&(0..r).map(|k| at_least * ndu[k] + m1 * d[k] * nu).collect::<Vec<_>>()),
            at_least * nw + m1 * c * nu,
            largest(&(0..r).map(|k| at_least * ndw[k] + m1 * (d[k] * nw + e[k] * nu + c * ndu[k]) + m2 * c * d[k] * nu).collect::<Vec<_>>()),
        ];
        let sums = [sum_u, largest(&sum_du), sum_w, largest(&sum_dw)];
        let errors: [f64; 4] = std::array::from_fn(|level| (tails_of[level] + sums[level]) * (1.0 + 4.0 * EPS));
        if errors.iter().zip(&chain.budgets).all(|(error, budget)| error <= budget) {
            return Ok(SignedChainValue { available, value, companion, value_response, companion_response, errors, trace });
        }
        if sums.iter().zip(&chain.budgets).any(|(sum, budget)| sum * (1.0 + 4.0 * EPS) > *budget) {
            return Err("Unknown: the signed chain did not meet its numerical resolution".into());
        }
        let couplings_len = chain.price.column.len()
            + chain.responses.iter().map(|response| response.rate.column.len() + response.increment.column.len()).sum::<usize>();
        work.charge((rows.column.len() + couplings_len + n).saturating_mul((2 + 3 * r).saturating_mul(columns)))?;
        record(&mut trace, chain.trace, &u, work)?;
        for k in 0..columns {
            for i in 0..n {
                value[k][i] += p * u[k][i];
                companion[k][i] += p * w[k][i];
            }
            for index in 0..r {
                for i in 0..n {
                    value_response[index][k][i] += p * du[index][k][i];
                    companion_response[index][k][i] += p * dw[index][k][i];
                }
            }
        }
        sum_u += p * (iu + (p_relative + 2.0 * EPS) * nu);
        sum_w += p * (iw + (p_relative + 2.0 * EPS) * nw);
        for index in 0..r {
            sum_du[index] += p * (idu[index] + (p_relative + 2.0 * EPS) * ndu[index]);
            sum_dw[index] += p * (idw[index] + (p_relative + 2.0 * EPS) * ndw[index]);
        }
        // One step of (I + A/Λ), every right side from the old vectors.
        let (mut step_u, mut step_w) = (0.0_f64, 0.0_f64);
        let (mut step_du, mut step_dw) = (vec![0.0_f64; r], vec![0.0_f64; r]);
        let zeros = vec![0.0; n];
        for k in 0..columns {
            let [ku, buffer, other, extra] = &mut scratch;
            let ku_rounding = couple(chain.price, &available, &u[k], ku);
            for (index, response) in chain.responses.iter().enumerate() {
                // ∂w ← P∂w + (D w + E u + K ∂u)/Λ.
                let dw_rounding = couple(&response.rate, &available, &w[k], buffer)
                    + couple(&response.increment, &available, &u[k], other)
                    + {
                        for i in 0..n {
                            extra[i] = buffer[i] + other[i];
                        }
                        couple(chain.price, &available, &du[index][k], buffer)
                    };
                for i in 0..n {
                    extra[i] += buffer[i];
                }
                let mut next = vec![0.0; n];
                let rounding = diffuse(rows, &available, lambda, row_len, &dw[index][k], extra, &mut next);
                step_dw[index] = step_dw[index].max(rounding + dw_rounding / lambda);
                dw[index][k] = next;
                // ∂u ← P∂u + D u/Λ.
                let du_rounding = couple(&response.rate, &available, &u[k], extra);
                let mut next = vec![0.0; n];
                let rounding = diffuse(rows, &available, lambda, row_len, &du[index][k], extra, &mut next);
                step_du[index] = step_du[index].max(rounding + du_rounding / lambda);
                du[index][k] = next;
            }
            // w ← Pw + K u/Λ; u ← Pu.
            let mut next = vec![0.0; n];
            step_w = step_w.max(diffuse(rows, &available, lambda, row_len, &w[k], ku, &mut next) + ku_rounding / lambda);
            w[k] = next;
            let mut next = vec![0.0; n];
            step_u = step_u.max(diffuse(rows, &available, lambda, row_len, &u[k], &zeros, &mut next));
            u[k] = next;
        }
        // P is non-expansive; each coupling multiplies its source's error.
        for index in 0..r {
            let old_du = idu[index];
            idw[index] += d[index] * iw + e[index] * iu + c * old_du + step_dw[index];
            idu[index] += d[index] * iu + step_du[index];
        }
        iw += c * iu + step_w;
        iu += step_u;
        m = m.checked_add(1).ok_or("signed chain iteration overflow")?;
    }
}

/// The counted functionals of `count_functionals` with the tilt response
/// chain (`signed_chain`) on rows built with `Counting::with_tilt_response`:
/// u, w and their slopes in θ_b and θ_a per functional; ∂u is not read
/// (the tilt keeps every fill group's mass), so only u, w and ∂w carry
/// budgets.
pub(crate) fn count_functionals_with_response(
    representatives: &Representatives, rows: &JointRows, functionals: &[&dyn Fn([u64; 2]) -> f64], seconds: f64,
    budgets: [f64; 3], trace: Option<TraceRequest<'_>>, work: &mut dyn SolverWork,
) -> Result<SignedChainValue> {
    let price = rows.price_increment.as_ref().ok_or("T/C rows were built without a counting extension")?;
    let response = rows.tilt_response.as_ref().ok_or("T/C rows were built without the tilt response")?;
    if functionals.is_empty() {
        return Err("no T/C functional requested".into());
    }
    let pairs = counted_pairs(representatives, rows, work)?;
    reserve_solver_items::<f64>(work, rows.len().checked_mul(functionals.len()).ok_or("T/C size overflow")?)?;
    let start: Vec<Vec<f64>> = functionals.iter().map(|f| pairs.iter().map(|&pair| f(pair)).collect()).collect();
    signed_chain(&SignedChain {
        rows, price, responses: &[&response[0], &response[1]], start: &start, seconds,
        budgets: [budgets[0], f64::INFINITY, budgets[1], budgets[2]],
        trace,
    }, work)
}

/// T_k and C_k per row for the requested levels: a reading of
/// `count_functionals` the tests check the T/C numerics with (production
/// reads the functionals its consumer needs directly, `forecast::fill_forecast`;
/// final design §5.4 "仅为实际标签/经济消费者算所需列").
#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CountMoments {
    pub levels: Vec<u64>,
    pub available: Vec<bool>,
    /// g_k(s) per level, per row: P(F ≥ k).
    pub probability: Vec<Vec<f64>>,
    /// w_k(s) per level, per row: E[ΔX · 1{F ≥ k}] in ticks.
    pub price: Vec<Vec<f64>>,
    pub probability_error: f64,
    /// Ticks.
    pub price_error: f64,
}

#[cfg(test)]
impl CountMoments {
    /// (T_k, C_k) of each level under a start law over rows.
    pub(crate) fn at(&self, start: &[(usize, f64)]) -> Result<Vec<(f64, f64)>> {
        let total: f64 = start.iter().map(|(_, mass)| mass).sum();
        if !(total.is_finite() && total > 0.0)
            || start.iter().any(|&(row, mass)| row >= self.available.len() || !self.available[row] || !(mass >= 0.0))
        {
            return Err("Unknown: a T/C start state has no counted moment".into());
        }
        Ok((0..self.levels.len()).map(|k| {
            let read = |table: &[Vec<f64>]| start.iter().map(|&(row, mass)| mass / total * table[k][row]).sum::<f64>();
            (read(&self.probability), read(&self.price))
        }).collect())
    }
}

/// The counted pair (bid, ask) of every row, without the frozen bit: a
/// leaf's from its class, a stopped row's from `JointRows::stopped`.
fn counted_pairs(representatives: &Representatives, rows: &JointRows, work: &mut dyn SolverWork) -> Result<Vec<[u64; 2]>> {
    let leaves = representatives.leaves.len();
    if leaves + rows.stopped.len() != rows.len() {
        return Err("T/C rows and leaves differ".into());
    }
    reserve_solver_items::<[u64; 2]>(work, rows.len())?;
    Ok((0..rows.len()).map(|row| {
        if row < leaves {
            representatives.leaves[row].class.counted.map(|count| count & !super::generator::COUNT_FROZEN)
        } else {
            rows.stopped[row - leaves]
        }
    }).collect())
}

/// E[f(F)] and E[ΔX·f(F)] (ticks) to the endpoint for each terminal
/// function f of the counted pair F = (F_b, F_a), on rows built with
/// `counting`: the signed block with K = L¹, u₀ = f(F), no forcing (§5.4:
/// any functional of the one joint count law, integrated directly).
pub(crate) fn count_functionals(
    representatives: &Representatives, rows: &JointRows, functionals: &[&dyn Fn([u64; 2]) -> f64], seconds: f64,
    value_budget: f64, companion_budget: f64, trace: Option<TraceRequest<'_>>, work: &mut dyn SolverWork,
) -> Result<SignedBlockValue> {
    let coupling = rows.price_increment.as_ref().ok_or("T/C rows were built without a counting extension")?;
    if functionals.is_empty() {
        return Err("no T/C functional requested".into());
    }
    let pairs = counted_pairs(representatives, rows, work)?;
    reserve_solver_items::<f64>(work, rows.len().checked_mul(2 * functionals.len()).ok_or("T/C size overflow")?)?;
    let start: Vec<Vec<f64>> = functionals.iter().map(|f| pairs.iter().map(|&pair| f(pair)).collect()).collect();
    let zeros = vec![vec![0.0; rows.len()]; functionals.len()];
    signed_block(&SignedBlock {
        rows, coupling, start: &start, start_companion: &zeros, forcing: None, forcing_companion: None, seconds,
        value_budget, companion_budget, trace,
    }, work)
}

/// T/C of one side's `levels` to the endpoint: g_k = P(F ≥ k),
/// w_k = E[ΔX·1{F ≥ k}].
#[cfg(test)]
pub(crate) fn count_moments(
    representatives: &Representatives, rows: &JointRows, counting: Counting, side: usize, levels: &[u64], seconds: f64,
    probability_budget: f64, price_budget: f64, work: &mut dyn SolverWork,
) -> Result<CountMoments> {
    let cap = counting.targets.get(side).copied().flatten().ok_or("T/C side is not counted")?.cap;
    if levels.is_empty() || levels.iter().any(|&k| k == 0 || k > cap) || levels.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err("invalid T/C request".into());
    }
    let functionals: Vec<Box<dyn Fn([u64; 2]) -> f64>> = levels.iter()
        .map(|&k| Box::new(move |pair: [u64; 2]| f64::from(u8::from(pair[side] >= k))) as Box<dyn Fn([u64; 2]) -> f64>)
        .collect();
    let references: Vec<&dyn Fn([u64; 2]) -> f64> = functionals.iter().map(|f| f.as_ref()).collect();
    let solved = count_functionals(representatives, rows, &references, seconds, probability_budget, price_budget, None, work)?;
    Ok(CountMoments {
        levels: levels.to_vec(),
        available: solved.available,
        probability: solved.value,
        price: solved.companion,
        probability_error: solved.value_error,
        price_error: solved.companion_error,
    })
}

/// The joint fill law of both sides to the endpoint (§5.4 "E[F_bF_a] 从同一
/// 联合分布直接积分"): P(F_b > 0, F_a > 0) and E[F_b F_a], each with its X
/// companion, on rows built with `Counting::both` capped at each order's
/// real lots (so the product is exact, not truncated).
#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JointFills {
    pub available: Vec<bool>,
    /// Per row: P(F_b > 0, F_a > 0).
    pub both: Vec<f64>,
    /// Per row: E[F_b F_a].
    pub product: Vec<f64>,
    /// Per row: E[ΔX · 1{F_b > 0, F_a > 0}] and E[ΔX · F_b F_a], ticks.
    pub both_price: Vec<f64>,
    pub product_price: Vec<f64>,
    pub value_error: f64,
    pub companion_error: f64,
}

#[cfg(test)]
pub(crate) fn joint_fills(
    representatives: &Representatives, rows: &JointRows, counting: Counting, seconds: f64,
    value_budget: f64, companion_budget: f64, work: &mut dyn SolverWork,
) -> Result<JointFills> {
    if counting.targets.iter().any(Option::is_none) {
        return Err("the joint fill law needs both sides counted".into());
    }
    let both = |pair: [u64; 2]| f64::from(u8::from(pair[0] > 0 && pair[1] > 0));
    let product = |pair: [u64; 2]| pair[0] as f64 * pair[1] as f64;
    let mut solved = count_functionals(representatives, rows, &[&both, &product], seconds, value_budget, companion_budget, None, work)?;
    let (product_price, both_price) = (solved.companion.pop().expect("two"), solved.companion.pop().expect("two"));
    let (product_value, both_value) = (solved.value.pop().expect("two"), solved.value.pop().expect("two"));
    Ok(JointFills {
        available: solved.available, both: both_value, product: product_value, both_price, product_price,
        value_error: solved.value_error, companion_error: solved.companion_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::generator::tests::{Law, Wait, base, constraints, economics, execution, mark, self_loop_chain};
    use super::super::generator::{CountTarget, Coupling, PredictedEvent, Representatives, StopRule, build_rows};
    use super::super::joint_fill::{self, Change, tests::test_contract};
    use crate::joint::control::OrderKey;

    /// L = [−λ, λ; 0, 0] with the fill moving X by `jump` ticks:
    /// T_1(s) = 1 − e^{−λs} exactly, C_1(s) = jump·T_1(s).
    fn fill_chain(lambda: f64, jump: i64, seconds: f64) -> (f64, f64, CountMoments) {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let key = OrderKey { id: 1, generation: 1 };
        let mut start = base();
        start.core.orders[0] = Some(joint_fill::Order { key, price_ticks: 100, ahead: 0, remaining: 1 });
        let law = Law(Box::new(move |state: &ModelState| Ok(if state.core.orders[0].is_some() {
            let mut changes = execution(0, 100, 1).to_vec();
            changes.push(Change::EconomicBbo(Some([100 + jump, 101 + jump])));
            vec![PredictedEvent { omitted: 0.0, rate: lambda, marks: vec![mark(1.0, changes, true)] }]
        } else {
            Vec::new()
        })));
        let counting = Counting::one(0, key, 1, StopRule::Horizon);
        let mut representatives = Representatives::default();
        representatives.add_exposure(start, 1.0, 1).unwrap();
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, Some(counting), &mut usize::MAX.clone()).unwrap();
        let moments = count_moments(&representatives, &rows, counting, 0, &[1], seconds, 1e-10, 1e-10, &mut usize::MAX.clone()).unwrap();
        let (t, c) = moments.at(&[(0, 1.0)]).unwrap()[0];
        (t, c, moments)
    }

    use super::super::generator::ModelState;

    /// A law whose marks carry the private fill price tilt θ⁰, as the
    /// production law's do (`forecast::tilt_fill_marks`).
    struct Tilted<'a> {
        law: &'a Law,
        theta: [f64; 2],
    }

    impl EventLaw for Tilted<'_> {
        fn fill_tilt(&self) -> Option<super::super::generator::FillTilt> {
            Some(super::super::generator::FillTilt { theta: self.theta, tick_atoms: 1 })
        }

        fn predict(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, work: &mut dyn SolverWork) -> Result<()> {
            let first = out.len();
            self.law.predict(state, out, work)?;
            for event in &mut out[first..] {
                crate::control::forecast::tilt_fill_marks(state, &mut event.marks, self.theta, 1)?;
            }
            Ok(())
        }
    }

    use super::super::generator::EventLaw;

    /// The tilt response chain against central differences of the same
    /// discretization: one own bid of one lot filled at rate λ by either of
    /// two marks (one own fill group) moving X by `jumps[0]` or `jumps[1]`
    /// ticks, each with base mass 1/2. At θ the tilted marks give
    /// E[ΔX·F](s) = T(s)·E_θ[S] with T = 1 − e^{−λs} and S the jump, so
    /// ∂/∂θ_b = T(s)·Var_θ[S] (closed form), ∂/∂θ_a = 0 (no own ask fills),
    /// and ∂E[F]/∂θ = 0 (the tilt keeps the group's mass). Rows are built
    /// at θ − h, θ and θ + h with the same `build_rows`; the analytic
    /// response at θ meets the central difference within the chain's error,
    /// the differences' errors over 2h and the truncation h²/6·|∂³/∂θ³| =
    /// h²/6·T·|κ₄(S)| ≤ h²/6·T·R⁴/8 (R the range of S: the fourth cumulant
    /// of a law on an interval of length R is at most R⁴/8).
    #[test]
    fn the_tilt_response_is_the_derivative_of_the_tilted_chain() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let key = OrderKey { id: 1, generation: 1 };
        let mut start = base();
        start.core.orders[0] = Some(joint_fill::Order { key, price_ticks: 100, ahead: 0, remaining: 1 });
        let (lambda, seconds, jumps) = (3.0, 0.4, [2_i64, -1]);
        let law = Law(Box::new(move |state: &ModelState| Ok(if state.core.orders[0].is_some() {
            let marks = jumps.map(|jump| {
                let mut changes = execution(0, 100, 1).to_vec();
                changes.push(Change::EconomicBbo(Some([100 + jump, 101 + jump])));
                mark(0.5, changes, true)
            });
            vec![PredictedEvent { omitted: 0.0, rate: lambda, marks: marks.to_vec() }]
        } else {
            Vec::new()
        })));
        let counting = Counting::one(0, key, 1, StopRule::Horizon);
        let lots = |pair: [u64; 2]| pair[0] as f64;
        // E[ΔX·F] at θ, with its error, from the production solve.
        let companion_at = |theta: [f64; 2]| -> (f64, f64) {
            let mut representatives = Representatives::default();
            representatives.add_exposure(start, 1.0, 1).unwrap();
            let rows = build_rows(&mut representatives, &Tilted { law: &law, theta }, &Wait, &economics, Some(counting), &mut usize::MAX.clone()).unwrap();
            let solved = count_functionals(&representatives, &rows, &[&lots], seconds, 1e-13, 1e-13, None, &mut usize::MAX.clone()).unwrap();
            (solved.companion[0][0], solved.companion_error)
        };
        let fill = -(-lambda * seconds).exp_m1();
        let (h, range) = (1e-4, (jumps[0] - jumps[1]).abs() as f64);
        for theta_b in [0.0, 0.3, -0.5] {
            let theta = [theta_b, 0.0];
            let mut representatives = Representatives::default();
            representatives.add_exposure(start, 1.0, 1).unwrap();
            let rows = build_rows(&mut representatives, &Tilted { law: &law, theta }, &Wait, &economics,
                Some(counting.with_tilt_response()), &mut usize::MAX.clone()).unwrap();
            let response = rows.tilt_response.as_ref().unwrap();
            let pairs = counted_pairs(&representatives, &rows, &mut usize::MAX.clone()).unwrap();
            let start_column: Vec<f64> = pairs.iter().map(|&pair| lots(pair)).collect();
            let chain = signed_chain(&SignedChain {
                rows: &rows, price: rows.price_increment.as_ref().unwrap(), responses: &[&response[0], &response[1]],
                start: std::slice::from_ref(&start_column), seconds, budgets: [1e-13; 4], trace: None,
            }, &mut usize::MAX.clone()).unwrap();
            let analytic = chain.companion_response[0][0][0];
            let ((plus, plus_error), (minus, minus_error)) = (companion_at([theta_b + h, 0.0]), companion_at([theta_b - h, 0.0]));
            let central = (plus - minus) / (2.0 * h);
            let tolerance = chain.errors[3] + (plus_error + minus_error) / (2.0 * h) + h * h / 6.0 * fill * range.powi(4) / 8.0;
            assert!((analytic - central).abs() <= tolerance, "θ={theta_b}: {analytic} vs {central} (±{tolerance})");
            // Closed form: T·Var_θ[S].
            let weights = jumps.map(|jump| (theta_b * jump as f64).exp());
            let total: f64 = weights.iter().sum();
            let mean: f64 = jumps.iter().zip(&weights).map(|(&jump, w)| w / total * jump as f64).sum();
            let variance: f64 = jumps.iter().zip(&weights).map(|(&jump, w)| w / total * (jump as f64 - mean).powi(2)).sum();
            assert!((analytic - fill * variance).abs() <= chain.errors[3] + 16.0 * EPS * fill * range * range, "θ={theta_b}");
            // No own ask fills; the tilt keeps the fill law.
            assert!(chain.companion_response[1][0][0].abs() <= chain.errors[3]);
            assert!(chain.value_response[0][0][0].abs() <= chain.errors[1]);
            // u and w are the production solve's.
            assert!((chain.companion[0][0] - companion_at(theta).0).abs() <= chain.errors[2] + companion_at(theta).1);
        }
    }

    /// The full model's response, through the integration weights: the
    /// two fill marks of `the_tilt_response_is_the_derivative_of_the_tilted_chain`
    /// lead to two states of one reached leaf (same class, BBO up 2 or down
    /// 1), whose stay weights are the entered occupation of the arrival flux
    /// φ = λ·p_θ(m) over the horizon (`Leaf`). From each, the BBO moves
    /// once more at its own rate (up 3 at rate 2, down 2 at rate ½) into a
    /// state of the same leaf that stays, so the leaf's self-loop increment
    /// (the diagonal of L¹) is the weighted mean of the points' rate·ΔX and
    /// moves with θ only through the weights. Rows rebuilt in full at θ ± h
    /// (arrivals, weights and all) give a central difference D(h); with
    /// D(2h) the truncation c·h² + O(h⁴) is at most |D(2h) − D(h)|/3 plus
    /// its own O(h⁴), so the analytic response meets D(h) within the chain's
    /// error, the solves' errors over 2h and |D(2h) − D(h)|.
    #[test]
    fn the_tilt_response_carries_the_arrival_weights() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let key = OrderKey { id: 1, generation: 1 };
        let mut start = base();
        start.core.orders[0] = Some(joint_fill::Order { key, price_ticks: 100, ahead: 0, remaining: 1 });
        let (lambda, seconds, jumps) = (3.0, 0.4, [2_i64, -1]);
        let law = Law(Box::new(move |state: &ModelState| Ok(if state.core.orders[0].is_some() {
            let marks = jumps.map(|jump| {
                let mut changes = execution(0, 100, 1).to_vec();
                changes.push(Change::EconomicBbo(Some([100 + jump, 101 + jump])));
                mark(0.5, changes, true)
            });
            vec![PredictedEvent { omitted: 0.0, rate: lambda, marks: marks.to_vec() }]
        } else {
            match state.core.economic_bbo_atoms {
                Some([102, 103]) => vec![PredictedEvent { omitted: 0.0, rate: 2.0, marks: vec![mark(1.0, vec![Change::EconomicBbo(Some([105, 106]))], true)] }],
                Some([99, 100]) => vec![PredictedEvent { omitted: 0.0, rate: 0.5, marks: vec![mark(1.0, vec![Change::EconomicBbo(Some([97, 98]))], true)] }],
                _ => Vec::new(),
            }
        })));
        let counting = Counting::one(0, key, 1, StopRule::Horizon);
        let lots = |pair: [u64; 2]| pair[0] as f64;
        let representatives = || {
            let mut representatives = Representatives::default();
            representatives.add_exposure(start, 1.0, 1).unwrap();
            representatives.horizon_seconds = Some(seconds);
            representatives
        };
        let companion_at = |theta: [f64; 2]| -> (f64, f64) {
            let mut representatives = representatives();
            let rows = build_rows(&mut representatives, &Tilted { law: &law, theta }, &Wait, &economics, Some(counting), &mut usize::MAX.clone()).unwrap();
            let solved = count_functionals(&representatives, &rows, &[&lots], seconds, 1e-13, 1e-13, None, &mut usize::MAX.clone()).unwrap();
            (solved.companion[0][0], solved.companion_error)
        };
        let h = 1e-4;
        let central = |theta_b: f64, step: f64| -> (f64, f64) {
            let ((plus, plus_error), (minus, minus_error)) = (companion_at([theta_b + step, 0.0]), companion_at([theta_b - step, 0.0]));
            ((plus - minus) / (2.0 * step), (plus_error + minus_error) / (2.0 * step))
        };
        for theta_b in [0.0, 0.3, -0.5] {
            let theta = [theta_b, 0.0];
            let mut representatives = representatives();
            let rows = build_rows(&mut representatives, &Tilted { law: &law, theta }, &Wait, &economics,
                Some(counting.with_tilt_response()), &mut usize::MAX.clone()).unwrap();
            // The reached leaf integrates more than one point, and their
            // arrivals move with θ.
            assert!(representatives.leaves.iter().any(|leaf| leaf.arrivals.len() >= 2
                && leaf.arrival_tilt.values().flat_map(|by_parent| by_parent.values()).any(|tilt| tilt.slope[0] != 0.0)));
            let response = rows.tilt_response.as_ref().unwrap();
            let pairs = counted_pairs(&representatives, &rows, &mut usize::MAX.clone()).unwrap();
            let start_column: Vec<f64> = pairs.iter().map(|&pair| lots(pair)).collect();
            let chain = signed_chain(&SignedChain {
                rows: &rows, price: rows.price_increment.as_ref().unwrap(), responses: &[&response[0], &response[1]],
                start: std::slice::from_ref(&start_column), seconds, budgets: [1e-13; 4], trace: None,
            }, &mut usize::MAX.clone()).unwrap();
            let analytic = chain.companion_response[0][0][0];
            let ((near, near_error), (far, far_error)) = (central(theta_b, h), central(theta_b, 2.0 * h));
            let tolerance = chain.errors[3] + near_error + far_error + (far - near).abs();
            assert!((analytic - near).abs() <= tolerance, "θ={theta_b}: {analytic} vs {near} (±{tolerance})");
            assert!(chain.companion_response[1][0][0].abs() <= chain.errors[3]);
        }
    }

    /// §8: the two-state chain's exact fill probability, for a short and a
    /// long horizon, within the returned error.
    #[test]
    fn the_two_state_chain_fills_with_one_minus_exp() {
        for (lambda, seconds) in [(2.0, 0.3), (5.0, 40.0)] {
            let (t, c, moments) = fill_chain(lambda, 0, seconds);
            let exact = -(-lambda * seconds).exp_m1();
            assert!((t - exact).abs() <= moments.probability_error + 1e-15, "{t} {exact}");
            assert!(c.abs() <= moments.price_error);
        }
    }

    /// §8: the same T with opposite C: the fill moving X up or down one
    /// tick gives C = ±T.
    #[test]
    fn the_same_fill_probability_can_carry_opposite_conditional_returns() {
        let (up_t, up_c, up) = fill_chain(1.5, 1, 0.8);
        let (down_t, down_c, down) = fill_chain(1.5, -1, 0.8);
        assert!((up_t - down_t).abs() <= up.probability_error + down.probability_error);
        let exact = -(-1.2_f64).exp_m1();
        assert!((up_c - exact).abs() <= up.price_error + 1e-15, "{up_c} {exact}");
        assert!((down_c + exact).abs() <= down.price_error + 1e-15, "{down_c}");
        assert!(up_c > 0.0 && down_c < 0.0);
    }

    /// The real self-loop drift d before the fill enters C through the
    /// tilt diagonal: C(s) = d(1 − e^{−λs})/λ − d s e^{−λs} (the fill
    /// itself does not move X, the filled state is absorbing).
    #[test]
    fn self_loop_increments_enter_the_conditional_return() {
        let (fill_rate, move_rate, seconds) = (0.5, 2.0, 1.3);
        let (representatives, rows, counting) = self_loop_chain(fill_rate, move_rate);
        let moments = count_moments(&representatives, &rows, counting, 0, &[1], seconds, 1e-10, 1e-10, &mut usize::MAX.clone()).unwrap();
        let (t, c) = moments.at(&[(0, 1.0)]).unwrap()[0];
        let drift = move_rate / 2.0;
        let decay = (-fill_rate * seconds).exp();
        assert!((t - (1.0 - decay)).abs() <= moments.probability_error + 1e-15);
        let exact = drift * (1.0 - decay) / fill_rate - drift * seconds * decay;
        assert!((c - exact).abs() <= moments.price_error + 1e-14, "{c} {exact}");
        // w'(0) = L¹g₀ = 0 at the unfilled row (g₀ = 0 there, the fill
        // moves no X) and the filled row is absorbing: C is O(s²) at 0.
        let short = count_moments(&representatives, &rows, counting, 0, &[1], 1e-6, 1e-10, 1e-10, &mut usize::MAX.clone()).unwrap();
        assert!(short.at(&[(0, 1.0)]).unwrap()[0].1.abs() <= short.price_error + 1e-12);
    }

    /// A stopping-time endpoint: the step ends at the first print or touch
    /// shift. A print filling the order (and moving X up one tick) at λ, a
    /// shift without a fill at μ: T_1 = λ/(λ+μ)(1 − e^{−(λ+μ)s}) and
    /// C_1 = T_1 (the stopping mark's own increment is kept; nothing moves
    /// after the stop).
    #[test]
    fn a_stopping_set_freezes_the_count_at_the_first_print_or_shift() {
        let (lambda, mu, seconds) = (1.5, 0.5, 0.9);
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let key = OrderKey { id: 1, generation: 1 };
        let mut start = base();
        start.core.orders[0] = Some(joint_fill::Order { key, price_ticks: 100, ahead: 0, remaining: 1 });
        let law = Law(Box::new(move |state: &ModelState| Ok(if state.core.orders[0].is_some() {
            let mut fill = execution(0, 100, 1).to_vec();
            fill.push(Change::EconomicBbo(Some([101, 102])));
            vec![
                PredictedEvent { omitted: 0.0, rate: lambda, marks: vec![mark(1.0, fill, true)] },
                PredictedEvent { omitted: 0.0, rate: mu, marks: vec![mark(1.0, vec![Change::EconomicBbo(Some([100, 102]))], true)] },
            ]
        } else {
            Vec::new()
        })));
        let counting = Counting::one(0, key, 1, StopRule::FirstPrintOrShift);
        let mut representatives = Representatives::default();
        representatives.add_exposure(start, 1.0, 1).unwrap();
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, Some(counting), &mut usize::MAX.clone()).unwrap();
        // One leaf and the two absorbing counts 0 and 1: no state after a stop.
        assert_eq!(representatives.leaves.len(), 1);
        assert_eq!(rows.stopped, vec![[0, 0], [1, 0]]);
        let moments = count_moments(&representatives, &rows, counting, 0, &[1], seconds, 1e-10, 1e-10, &mut usize::MAX.clone()).unwrap();
        let (t, c) = moments.at(&[(0, 1.0)]).unwrap()[0];
        let exact = lambda / (lambda + mu) * -(-(lambda + mu) * seconds).exp_m1();
        assert!((t - exact).abs() <= moments.probability_error + 1e-15, "{t} {exact}");
        assert!((c - exact).abs() <= moments.price_error + 1e-15, "{c} {exact}");
    }

    /// The companion with K = ∂L is the parameter derivative: on
    /// L = [−λ, λ; 0, 0], u₀ = (0, 1), ∂u_A/∂λ = s e^{−λs}; with a forcing
    /// b = (1, 0) and ∂b = 0 the value adds (1 − e^{−λs})/λ.
    #[test]
    fn the_companion_of_a_derivative_block_is_the_parameter_derivative() {
        let (lambda, seconds) = (2.0, 0.6);
        let rows = JointRows::from_csr(
            vec![0, 1, 1], vec![1], vec![lambda], vec![crate::control::interval::Interval::point(0.0); 2],
        ).unwrap();
        let derivative = Coupling { row_start: vec![0, 1, 1], column: vec![1], value: vec![1.0], diagonal: vec![-1.0, 0.0] };
        let solved = signed_block(&SignedBlock {
            rows: &rows, coupling: &derivative, start: &[vec![0.0, 1.0]], start_companion: &[vec![0.0, 0.0]],
            forcing: Some(&[vec![1.0, 0.0]]), forcing_companion: None, seconds, value_budget: 1e-11, companion_budget: 1e-11,
            trace: None,
        }, &mut usize::MAX.clone()).unwrap();
        let decay = (-lambda * seconds).exp();
        let value = (1.0 - decay) + (1.0 - decay) / lambda;
        assert!((solved.value[0][0] - value).abs() <= solved.value_error + 1e-15);
        // d/dλ of the forcing part (1 − e^{−λs})/λ is s e^{−λs}/λ − (1 − e^{−λs})/λ².
        let companion = seconds * decay + seconds * decay / lambda - (1.0 - decay) / (lambda * lambda);
        assert!((solved.companion[0][0] - companion).abs() <= solved.companion_error + 1e-14, "{} {companion}", solved.companion[0][0]);
    }

    /// Freezing the count, not the chain: an order of 2 lots fills 1 at a
    /// print (λ, X +1), which freezes the count; a later print fills the
    /// other lot (μ, X +1 again). Frozen: T_1 = 1 − e^{−λs}, T_2 = 0 and
    /// C_1 = T_1 + P(both prints by s) (X keeps moving to the horizon);
    /// without a stop T_2 = P(both prints by s),
    /// P = 1 − (μe^{−λs} − λe^{−μs})/(μ − λ).
    #[test]
    fn a_frozen_count_keeps_the_chain_moving_to_the_horizon() {
        let (lambda, mu, seconds) = (1.2, 0.5, 1.4);
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let key = OrderKey { id: 1, generation: 1 };
        let mut start = base();
        start.core.orders[0] = Some(joint_fill::Order { key, price_ticks: 100, ahead: 0, remaining: 2 });
        let law = Law(Box::new(move |state: &ModelState| {
            let Some(order) = state.core.orders[0] else { return Ok(Vec::new()) };
            let [bid, ask] = state.core.economic_bbo_atoms.unwrap();
            let rate = if order.remaining == 2 { lambda } else { mu };
            let mut changes = execution(0, 100, 1).to_vec();
            changes.push(Change::EconomicBbo(Some([bid + 1, ask + 1])));
            Ok(vec![PredictedEvent { omitted: 0.0, rate, marks: vec![mark(1.0, changes, true)] }])
        }));
        let both_by = 1.0 - (mu * (-lambda * seconds).exp() - lambda * (-mu * seconds).exp()) / (mu - lambda);
        let first_by = -(-lambda * seconds).exp_m1();
        for stop in [StopRule::FreezeCountAtFirstPrintOrShift, StopRule::Horizon] {
            let counting = Counting::one(0, key, 2, stop);
            let mut representatives = Representatives::default();
            representatives.add_exposure(start, 1.0, 1).unwrap();
            let rows = build_rows(&mut representatives, &law, &Wait, &economics, Some(counting), &mut usize::MAX.clone()).unwrap();
            assert!(rows.stopped.is_empty());
            let moments = count_moments(&representatives, &rows, counting, 0, &[1, 2], seconds, 1e-10, 1e-10, &mut usize::MAX.clone()).unwrap();
            let read = moments.at(&[(0, 1.0)]).unwrap();
            let tolerance = |error: f64| error + 1e-14;
            assert!((read[0].0 - first_by).abs() <= tolerance(moments.probability_error));
            // X moves +1 at each print, frozen or not.
            assert!((read[0].1 - (first_by + both_by)).abs() <= tolerance(moments.price_error), "{stop:?} {}", read[0].1);
            let second = if stop == StopRule::Horizon { both_by } else { 0.0 };
            assert!((read[1].0 - second).abs() <= tolerance(moments.probability_error), "{stop:?} {}", read[1].0);
        }
    }

    /// Both sides counted on one joint law: one event (rate λ) fills both
    /// orders whole (p: 2 bid lots and 3 ask lots), the bid only (q) or the
    /// ask only (r); every successor is absorbing. P(F_b > 0, F_a > 0) =
    /// p(1 − e^{−λs}) but E[F_b F_a] = 6p(1 − e^{−λs}) (caps at the real 2
    /// and 3 lots keep the product exact); the bid alone (p + q)(1 − e^{−λs});
    /// nothing moves X.
    #[test]
    fn both_sides_counted_give_the_joint_fill_law() {
        let (lambda, seconds) = (1.2, 0.7);
        let (p, q, r) = (0.5, 0.3, 0.2);
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let (bid, ask) = (OrderKey { id: 1, generation: 1 }, OrderKey { id: 2, generation: 1 });
        let mut start = base();
        start.core.orders = [
            Some(joint_fill::Order { key: bid, price_ticks: 100, ahead: 0, remaining: 2 }),
            Some(joint_fill::Order { key: ask, price_ticks: 101, ahead: 0, remaining: 3 }),
        ];
        let law = Law(Box::new(move |state: &ModelState| Ok(if state.core.orders.iter().all(Option::is_some) {
            let both: Vec<Change> = execution(0, 100, 2).into_iter().chain(execution(1, 101, 3)).collect();
            vec![PredictedEvent { omitted: 0.0, rate: lambda, marks: vec![
                mark(p, both, true), mark(q, execution(0, 100, 2).to_vec(), true), mark(r, execution(1, 101, 3).to_vec(), true),
            ] }]
        } else {
            Vec::new()
        })));
        let counting = Counting::both(
            CountTarget { generation: bid, cap: 2 }, CountTarget { generation: ask, cap: 3 }, StopRule::Horizon,
        );
        let mut representatives = Representatives::default();
        representatives.add_exposure(start, 1.0, 1).unwrap();
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, Some(counting), &mut usize::MAX.clone()).unwrap();
        let joint = joint_fills(&representatives, &rows, counting, seconds, 1e-10, 1e-10, &mut usize::MAX.clone()).unwrap();
        let filled = -(-lambda * seconds).exp_m1();
        assert!((joint.both[0] - p * filled).abs() <= joint.value_error + 1e-15);
        assert!((joint.product[0] - 6.0 * p * filled).abs() <= joint.value_error + 1e-14);
        assert!(joint.both_price[0].abs() <= joint.companion_error && joint.product_price[0].abs() <= joint.companion_error);
        let bid_only = count_moments(&representatives, &rows, counting, 0, &[1, 2], seconds, 1e-10, 1e-10, &mut usize::MAX.clone()).unwrap();
        let read = bid_only.at(&[(0, 1.0)]).unwrap();
        // The whole 2 lots fill at once: P(F_b ≥ 1) = P(F_b ≥ 2).
        assert!((read[0].0 - (p + q) * filled).abs() <= bid_only.probability_error + 1e-15);
        assert!((read[1].0 - (p + q) * filled).abs() <= bid_only.probability_error + 1e-15);
    }

    /// The queue's progress needs the exact queue axis: an order with 2
    /// lots ahead, removals ahead at ν and prints at λ = ν, the count
    /// stopping at the first print. It fills only if both lots ahead leave
    /// before the first print: P(F > 0) = (ν/(ν + λ))² = 0.25. Aggregated
    /// on the coarse leaf the removals fold back into the start leaf as a
    /// self-loop and the forecast is 0; with `with_exact_axes` on the ahead
    /// and remaining axes each queue position is its own leaf and the value
    /// is exact.
    #[test]
    fn exact_queue_axes_keep_the_queue_progress() {
        use super::super::generator::axis;
        let (nu, lambda, seconds) = (1.0, 1.0, 60.0);
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let key = OrderKey { id: 1, generation: 1 };
        let mut start = base();
        start.core.orders[0] = Some(joint_fill::Order { key, price_ticks: 100, ahead: 2, remaining: 1 });
        let law = Law(Box::new(move |state: &ModelState| {
            let Some(order) = state.core.orders[0] else { return Ok(Vec::new()) };
            let mut print = vec![Change::Serve { side: 0, price_ticks: 100, lots: 1 }];
            if order.ahead == 0 {
                print.push(Change::Report { side: 0 });
            }
            print.push(Change::EconomicBbo(Some([100, 101])));
            let mut events = vec![PredictedEvent { omitted: 0.0, rate: lambda, marks: vec![mark(1.0, print, true)] }];
            if order.ahead > 0 {
                events.push(PredictedEvent { omitted: 0.0, rate: nu, marks: vec![mark(1.0, vec![
                    Change::RemoveAhead { side: 0, price_ticks: 100, lots: 1 },
                ], true)] });
            }
            Ok(events)
        }));
        let counting = Counting::one(0, key, 1, StopRule::FirstPrintOrShift);
        let forecast = |mut representatives: Representatives| -> (f64, f64) {
            representatives.add_exposure(start, 1.0, 1).unwrap();
            let rows = build_rows(&mut representatives, &law, &Wait, &economics, Some(counting), &mut usize::MAX.clone()).unwrap();
            let moments = count_moments(&representatives, &rows, counting, 0, &[1], seconds, 1e-10, 1e-10, &mut usize::MAX.clone()).unwrap();
            (moments.at(&[(0, 1.0)]).unwrap()[0].0, moments.probability_error)
        };
        let (coarse, coarse_error) = forecast(Representatives::default());
        assert!(coarse.abs() <= coarse_error + 1e-15, "{coarse}");
        let exact_axes = [axis::AHEAD[0], axis::REMAINING[0]];
        let (exact, error) = forecast(Representatives::default().with_exact_axes(&exact_axes).unwrap());
        let truth = (nu / (nu + lambda)) * (nu / (nu + lambda));
        assert!((exact - truth).abs() <= error + 1e-12, "{exact} {truth}");
    }
}
