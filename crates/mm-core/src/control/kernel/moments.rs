//! The one signed block propagation of the joint generator (final design
//! §5.4), and the conditional fill economics T/C on its counting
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
//! No fixed target: the sum is taken until a further step would lower no
//! error below the rounding already accumulated (every read level's tail
//! at most its rounding sum). Both bounds govern convergence. The signed
//! block returns the value error to its caller. Refused work or memory
//! leaves a solve Unknown. A row that is not
//! built, or that reaches one through L or K, has no value. Only the
//! requested columns are computed.

use super::generator::{Coupling, JointRows, Representatives, RowStatus, TiltCoupling};
use crate::Result;
use crate::control::inventory::{SolverWork, reserve_solver_items, vec_heap, with_workspace};
use crate::control::value::PoissonTails;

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

/// u(s) and w(s) per column, per row, with the sup-norm error bound for u(s).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SignedBlockValue {
    pub available: Vec<bool>,
    pub value: Vec<Vec<f64>>,
    pub companion: Vec<Vec<f64>>,
    pub value_error: f64,
    pub trace: Option<Trace>,
}

fn record(trace: &mut Option<Trace>, request: Option<TraceRequest<'_>>, u: &[Vec<f64>], work: &mut dyn SolverWork) -> Result<()> {
    let (Some(trace), Some(request)) = (trace.as_mut(), request) else { return Ok(()) };
    for (steps, &column) in trace.steps.iter_mut().zip(request.columns) {
        let values = u.get(column).ok_or("trace column outside the system")?;
        if steps.len() == steps.capacity() {
            let old = steps.capacity();
            let capacity = old.max(1).checked_add(old).ok_or("trace capacity overflow")?;
            reserve_solver_items::<f64>(work, capacity)?;
            steps.try_reserve_exact(capacity - old)
                .map_err(|_| crate::control::inventory::allocation_refused(work, "count trace allocation failed"))?;
            work.release_scratch((old * std::mem::size_of::<f64>()) as u64);
        }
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
    u: &mut [Vec<f64>], w: &mut [Vec<f64>], scratch: &mut [f64], next: &mut [Vec<f64>; 2],
) -> (f64, f64) {
    let n = rows.len();
    let row_len = (0..n).map(|i| rows.row_start[i + 1] - rows.row_start[i]).max().unwrap_or(0) as f64;
    let (mut step_u, mut step_w) = (0.0_f64, 0.0_f64);
    for (u, w) in u.iter_mut().zip(w.iter_mut()) {
        step_w = step_w.max(couple(coupling, available, u, scratch) / lambda);
        let [next_u, next_w] = next;
        // Masked inputs start at zero and are never updated.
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
        std::mem::swap(u, next_u);
        std::mem::swap(w, next_w);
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
    {
        return Err("invalid signed block system".into());
    }
    reserve_solver_items::<bool>(work, n)?;
    reserve_solver_items::<Vec<f64>>(work, columns.saturating_mul(7))?;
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
        for k in 0..columns {
            couple(coupling, &available, &u[k], &mut scratch);
            let ku = scratch.clone();
            couple(coupling, &available, &fu[k], &mut scratch);
            for i in 0..n {
                value[k][i] += s * fu[k][i];
                companion[k][i] += s * (ku[i] + fw[k][i]) + s * s / 2.0 * scratch[i];
            }
        }
        let value_error = 4.0 * EPS * (sup(&value, &available) + s * sup(&fu, &available));
        let mut trace = block.trace.map(|request| Trace { rate: 0.0, steps: vec![Vec::new(); request.columns.len()] });
        record(&mut trace, block.trace, &u, work)?;
        return Ok(SignedBlockValue { available, value, companion, value_error, trace });
    }
    let x = lambda * s;
    let c = c_norm / lambda;
    let mut tails = PoissonTails::admitted(x, work)?;
    let mut value = vec![vec![0.0; n]; columns];
    let mut companion = vec![vec![0.0; n]; columns];
    if block.trace.is_some() && block.forcing.is_some() {
        return Err("a trace reads an unforced system".into());
    }
    let mut trace = block.trace.map(|request| Trace { rate: lambda, steps: vec![Vec::new(); request.columns.len()] });
    // Iterate rounding sup bounds of the four sequences and of the sums.
    let (mut iu, mut iw, mut ifu, mut ifw) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    let (mut sum_u, mut sum_w) = (0.0_f64, 0.0_f64);
    let mut next = [vec![0.0; n], vec![0.0; n]];
    let mut m = 0u64;
    loop {
        let tail = tails.advance()?;
        let (p, p_relative) = tails.pmf(m);
        let at_least = tail.survival + tail.survival_error + p * (1.0 + p_relative);
        let (nu, nw, nfu, nfw) = (sup(&u, &available), sup(&w, &available), sup(&fu, &available), sup(&fw, &available));
        let value_tail = at_least * nu + nfu * tail.m1_upper() / lambda;
        let companion_tail = at_least * nw + c * nu * tail.m1_upper()
            + (nfw * tail.m1_upper() + c * nfu * tail.m2_upper() / 2.0) / lambda;
        let value_error = (value_tail + sum_u) * (1.0 + 4.0 * EPS);
        // Solved to the arithmetic's own level: a further step would lower
        // no error below the rounding already accumulated.
        if value_tail <= sum_u && companion_tail <= sum_w {
            return Ok(SignedBlockValue { available, value, companion, value_error, trace });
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
        let (su, sw) = step(rows, coupling, &available, lambda, &mut u, &mut w, &mut scratch, &mut next);
        let (sfu, sfw) = step(rows, coupling, &available, lambda, &mut fu, &mut fw, &mut scratch, &mut next);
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

    {
        return Err("invalid signed chain".into());
    }
    // Rows with a value: built, reaching only such rows through L or any
    // coupling of the chain.
    // One closure over the union of all couplings suffices.
    reserve_solver_items::<bool>(work, n)?;
    reserve_solver_items::<Vec<f64>>(work, columns.saturating_mul(4 + 4 * r))?;
    reserve_solver_items::<Vec<Vec<f64>>>(work, 4 * r)?;
    reserve_solver_items::<[f64; 10]>(work, r)?;
    let mut available: Vec<_> = rows.status.iter().map(|s| *s == RowStatus::Built).collect();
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
        let mut trace = chain.trace.map(|request| Trace { rate: 0.0, steps: vec![Vec::new(); request.columns.len()] });
        record(&mut trace, chain.trace, &masked, work)?;
        return Ok(SignedChainValue { available, value: masked, companion, value_response, companion_response, errors, trace });
    }
    let x = lambda * s;
    let (c, d, e): (f64, Vec<f64>, Vec<f64>) = (c / lambda, d.iter().map(|v| v / lambda).collect(), e.iter().map(|v| v / lambda).collect());
    let row_len = (0..n).map(|i| rows.row_start[i + 1] - rows.row_start[i]).max().unwrap_or(0) as f64;
    let mut tails = PoissonTails::admitted(x, work)?;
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
    let mut next = vec![0.0; n];
    let zeros = vec![0.0; n];
    let (mut step_du, mut step_dw) = (vec![0.0_f64; r], vec![0.0_f64; r]);
    let (mut ndu, mut ndw) = (vec![0.0; r], vec![0.0; r]);
    let largest = |values: &[f64]| values.iter().copied().fold(0.0, f64::max);
    let mut m = 0u64;
    loop {
        let tail = tails.advance()?;
        let (p, p_relative) = tails.pmf(m);
        let at_least = tail.survival + tail.survival_error + p * (1.0 + p_relative);
        let (m1, m2) = (tail.m1_upper(), tail.m2_upper());
        let nu = sup(&u, &available);
        let nw = sup(&w, &available);
        for k in 0..r {
            ndu[k] = sup(&du[k], &available);
            ndw[k] = sup(&dw[k], &available);
        }
        // From m on: ‖w_j‖ ≤ ‖w_m‖ + (j−m)c‖u_m‖; ‖∂u_j‖ ≤ ‖∂u_m‖ +
        // (j−m)d‖u_m‖; ‖∂w_j‖ ≤ ‖∂w_m‖ + (j−m)(d‖w_m‖ + e‖u_m‖ + c‖∂u_m‖)
        // + (j−m)(j−m−1)·cd‖u_m‖ (all in units of Λ).
        let tails_of = [
            at_least * nu,
            (0..r).map(|k| at_least * ndu[k] + m1 * d[k] * nu).fold(0.0, f64::max),
            at_least * nw + m1 * c * nu,
            (0..r).map(|k| at_least * ndw[k] + m1 * (d[k] * nw + e[k] * nu + c * ndu[k]) + m2 * c * d[k] * nu).fold(0.0, f64::max),
        ];
        let sums = [sum_u, largest(&sum_du), sum_w, largest(&sum_dw)];
        let errors: [f64; 4] = std::array::from_fn(|level| (tails_of[level] + sums[level]) * (1.0 + 4.0 * EPS));
        // Solved to the arithmetic's own level on the levels read (u, w,
        // ∂w; ∂u enters them through their tails).
        if [0, 2, 3].iter().all(|&level| tails_of[level] <= sums[level]) {
            return Ok(SignedChainValue { available, value, companion, value_response, companion_response, errors, trace });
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
        step_du.fill(0.0);
        step_dw.fill(0.0);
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
                let rounding = diffuse(rows, &available, lambda, row_len, &dw[index][k], extra, &mut next);
                step_dw[index] = step_dw[index].max(rounding + dw_rounding / lambda);
                std::mem::swap(&mut dw[index][k], &mut next);
                // ∂u ← P∂u + D u/Λ.
                let du_rounding = couple(&response.rate, &available, &u[k], extra);
                let rounding = diffuse(rows, &available, lambda, row_len, &du[index][k], extra, &mut next);
                step_du[index] = step_du[index].max(rounding + du_rounding / lambda);
                std::mem::swap(&mut du[index][k], &mut next);
            }
            // w ← Pw + K u/Λ; u ← Pu.
            step_w = step_w.max(diffuse(rows, &available, lambda, row_len, &w[k], ku, &mut next) + ku_rounding / lambda);
            std::mem::swap(&mut w[k], &mut next);
            step_u = step_u.max(diffuse(rows, &available, lambda, row_len, &u[k], &zeros, &mut next));
            std::mem::swap(&mut u[k], &mut next);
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

fn columns_bytes(columns: &Vec<Vec<f64>>) -> u64 {
    columns.iter().map(vec_heap).fold(vec_heap(columns), u64::saturating_add)
}

fn solution_bytes(mask: &Vec<bool>, values: &Vec<Vec<f64>>, companion: &Vec<Vec<f64>>, trace: &Option<Trace>) -> u64 {
    vec_heap(mask).saturating_add(columns_bytes(values)).saturating_add(columns_bytes(companion))
        .saturating_add(trace.as_ref().map_or(0, |trace| columns_bytes(&trace.steps)))
}

/// The counted functionals of `count_functionals` with the tilt response
/// chain (`signed_chain`) on rows built with `Counting::with_tilt_response`:
/// u, w and their slopes in θ_b and θ_a per functional; ∂u is not read
/// (the tilt keeps every fill group's mass), so only u, w and ∂w carry
/// budgets.
pub(crate) fn count_functionals_with_response(
    representatives: &Representatives, rows: &JointRows, functionals: &[&dyn Fn([u64; 2]) -> f64], seconds: f64,
    trace: Option<TraceRequest<'_>>, work: &mut dyn SolverWork,
) -> Result<SignedChainValue> {
    let price = rows.price_increment.as_ref().ok_or("T/C rows were built without a counting extension")?;
    let response = rows.tilt_response.as_ref().ok_or("T/C rows were built without the tilt response")?;
    if functionals.is_empty() {
        return Err("no T/C functional requested".into());
    }
    with_workspace(work, |result: &SignedChainValue| {
        [&result.value_response, &result.companion_response].into_iter().fold(
            solution_bytes(&result.available, &result.value, &result.companion, &result.trace),
            |total, matrices| matrices.iter().map(columns_bytes).fold(total.saturating_add(vec_heap(matrices)), u64::saturating_add),
        )
    }, |work| {
        reserve_solver_items::<Vec<f64>>(work, 1 * functionals.len() + trace.map_or(0, |t| t.columns.len()))?;
        let pairs = counted_pairs(representatives, rows, work)?;
        reserve_solver_items::<f64>(work, rows.len().checked_mul(functionals.len()).ok_or("T/C size overflow")?)?;
        let start: Vec<Vec<f64>> = functionals.iter().map(|f| pairs.iter().map(|&pair| f(pair)).collect()).collect();
        signed_chain(&SignedChain {
            rows, price, responses: &[&response[0], &response[1]], start: &start, seconds,
            trace,
        }, work)
    })
}

/// The counted pair (bid, ask) of every row, without the frozen bit: a
/// state's from its class, a stopped row's from `JointRows::stopped`.
fn counted_pairs(representatives: &Representatives, rows: &JointRows, work: &mut dyn SolverWork) -> Result<Vec<[u64; 2]>> {
    let nodes = representatives.len();
    if nodes + rows.stopped.len() != rows.len() {
        return Err("T/C rows and states differ".into());
    }
    reserve_solver_items::<[u64; 2]>(work, rows.len())?;
    Ok((0..rows.len()).map(|row| {
        if row < nodes {
            representatives.nodes[row].counts().map(|count| count & !super::generator::COUNT_FROZEN)
        } else {
            rows.stopped[row - nodes]
        }
    }).collect())
}

/// E[f(F)] and E[ΔX·f(F)] (ticks) to the endpoint for each terminal
/// function f of the counted pair F = (F_b, F_a), on rows built with
/// `counting`: the signed block with K = L¹, u₀ = f(F), no forcing (§5.4:
/// any functional of the one joint count law, integrated directly).
pub(crate) fn count_functionals(
    representatives: &Representatives, rows: &JointRows, functionals: &[&dyn Fn([u64; 2]) -> f64], seconds: f64,
    trace: Option<TraceRequest<'_>>, work: &mut dyn SolverWork,
) -> Result<SignedBlockValue> {
    let coupling = rows.price_increment.as_ref().ok_or("T/C rows were built without a counting extension")?;
    if functionals.is_empty() {
        return Err("no T/C functional requested".into());
    }
    with_workspace(work, |result: &SignedBlockValue| {
        solution_bytes(&result.available, &result.value, &result.companion, &result.trace)
    }, |work| {
        reserve_solver_items::<Vec<f64>>(work, 2 * functionals.len() + trace.map_or(0, |t| t.columns.len()))?;
        let pairs = counted_pairs(representatives, rows, work)?;
        reserve_solver_items::<f64>(work, rows.len().checked_mul(2 * functionals.len()).ok_or("T/C size overflow")?)?;
        let start: Vec<Vec<f64>> = functionals.iter().map(|f| pairs.iter().map(|&pair| f(pair)).collect()).collect();
        let zeros = vec![vec![0.0; rows.len()]; functionals.len()];
        signed_block(&SignedBlock {
            rows, coupling, start: &start, start_companion: &zeros, forcing: None, forcing_companion: None, seconds,
            trace,
        }, work)
    })
}
