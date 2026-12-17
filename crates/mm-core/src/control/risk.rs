//! Side order is passive bid, ask. All prices and residuals are in ticks.
use super::{execution::OrderBelief, fair::Fair, select::ControlInputs, snapshot::LocalContinuation};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Debug, Clone, Default)]
pub(crate) struct Feedback {
    basis: String,
    samples: Arc<BTreeMap<(bool, u64), [Estimate; 2]>>,
    pending: [Option<Pending>; 2],
}
#[derive(Debug, Clone)]
struct Pending {
    end: u64,
    regime: bool,
    horizon: u64,
    expected: f64,
    discount: f64,
    last: f64,
    until: u64,
}
#[derive(Debug, Clone, Default)]
struct Estimate {
    end: u64,
    mass: f64,
    mass2: f64,
    mean: f64,
    variance: f64,
    discount: f64,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Selection {
    pub effective_windows: f64,
    pub mean_adverse_ticks: Option<f64>,
    pub premium_ticks: f64,
}
impl Feedback {
    pub(crate) fn for_basis(&self, basis: &str) -> Self {
        if self.basis == basis {
            self.clone()
        } else {
            Self::default()
        }
    }
    pub(crate) fn advance(&mut self, basis: Option<&str>, now: u64, cut: Option<(f64, u64)>) {
        let Some(basis) = basis else {
            *self = Self::default();
            return;
        };
        if self.basis != basis {
            *self = Self {
                basis: basis.into(),
                ..Default::default()
            };
        }
        let Some((mid, until)) = cut else {
            self.pending = [None, None];
            return;
        };
        for (s, slot) in self.pending.iter_mut().enumerate() {
            let Some(mut o) = slot.take() else { continue };
            if o.until <= now.min(o.end) {
                continue;
            }
            if now <= o.end {
                o.last = mid;
                o.until = until;
            }
            if now < o.end {
                *slot = Some(o);
                continue;
            }
            let loss = [1., -1.][s] * (o.expected - o.last);
            let v = &mut Arc::make_mut(&mut self.samples)
                .entry((o.regime, o.horizon))
                .or_default()[s];
            let decay = (-o.discount * o.end.saturating_sub(v.end) as f64 * 1e-9).exp();
            let old = v.mass * decay;
            v.mass = old + 1.;
            v.mass2 = v.mass2 * decay * decay + 1.;
            let diff = loss - v.mean;
            v.variance = old / v.mass * (v.variance + diff * diff / v.mass);
            v.mean += diff / v.mass;
            v.end = o.end;
            v.discount = o.discount;
        }
    }
    /// One open interval per side, even for many partial fills in one packet.
    pub(crate) fn start(
        &mut self,
        s: usize,
        origin: u64,
        now: u64,
        f: &Fair,
        cut: (f64, u64),
        discount: f64,
    ) {
        let Some(end) = origin.checked_add(f.horizon_ns) else {
            return;
        };
        let public_error = f.risk.validation_bias;
        if !public_error.is_finite() || f.risk.validation_windows <= 1. {
            return;
        }
        if self.pending[s].is_some() || end <= now || origin > now || self.basis.is_empty() {
            return;
        }
        self.pending[s] = Some(Pending {
            end,
            regime: f.excitation_dominant,
            horizon: f.horizon_ns,
            expected: f.price + public_error,
            discount,
            last: cut.0,
            until: cut.1,
        });
    }
    fn at(&self, s: usize, now: u64, f: &Fair) -> Selection {
        let Some(rows) = self.samples.get(&(f.excitation_dominant, f.horizon_ns)) else {
            return Selection::default();
        };
        let v = &rows[s];
        if v.mass2 <= 0. {
            return Selection::default();
        }
        let n = v.mass * v.mass / v.mass2;
        let age = (-v.discount * now.saturating_sub(v.end) as f64 * 1e-9).exp();
        let information = (n - 1.).max(0.) * age;
        let noise = v.variance.max(f.price_mse);
        let signal = v.mean.max(0.).powi(2) * information;
        let premium = if signal > 0. {
            v.mean * signal / (signal + noise)
        } else {
            0.
        };
        Selection {
            effective_windows: n,
            mean_adverse_ticks: Some(v.mean),
            premium_ticks: premium,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct SideRisk {
    pub selection: Selection,
    pub curvature: f64,
    pub reverse_lots_per_second: Option<f64>,
    pub queue_ahead: Option<f64>,
    pub release_seconds: Option<f64>,
    pub exit_limit_lots: i64,
    pub market_width: f64,
    pub uncertainty_ticks: f64,
    pub latency_ticks: f64,
    pub margin_pressure: f64,
    pub reachable_lots: f64,
    pub utilization: f64,
    pub downside_rate: f64,
    pub inventory_width: f64,
    pub half_width: f64,
    pub size_factor: f64,
    pub size_risk_ticks: f64,
    pub cancel_ticks: f64,
    pub relative_loss: f64,
}

#[derive(Clone, Copy)]
struct Exit {
    flow: f64,
    rate: f64,
    ahead: f64,
}
fn exit(f: &Fair, s: usize, d: usize, order: Option<&OrderBelief>) -> Option<Exit> {
    let row = f.ladder.get(d)?;
    let ahead = order
        .and_then(|o| o.queue_ahead_lots.as_ref())
        .map(|a| a.upper)
        .or(row.projected_depth[s])?;
    let flow = row.service[s]?;
    let rate = flow * 1e9 / f.horizon_ns.checked_sub(f.side_lag_ns[s])? as f64;
    (rate.is_finite() && rate > 0. && ahead.is_finite() && ahead >= 0.).then_some(Exit { flow, rate, ahead })
}
pub(crate) fn distance(i: &ControlInputs<'_>, s: usize, price: i64) -> Option<usize> {
    let d = if s == 0 {
        i.touch.bid_ticks.checked_sub(price)?
    } else {
        price.checked_sub(i.touch.ask_ticks)?
    };
    usize::try_from(d).ok()
}

/// Capacity for the whole passive order. Deduct other reachable same-side
/// exposure, but do not count the order being replaced twice.
fn capacity(
    i: &ControlInputs<'_>,
    c: &LocalContinuation,
    f: &Fair,
    s: usize,
    held: i64,
    exit: Option<Exit>,
) -> i64 {
    let [low, high] = i.reachable_inventory_lots;
    let other = if s == 0 { high } else { low.saturating_neg() }.saturating_sub(held);
    let available = c
        .operating_end_ns
        .saturating_sub(c.table_ns(i.now_ns))
        .min(i.earliest_funding_ns.saturating_sub(i.now_ns).saturating_sub(1))
        .saturating_sub(f.side_lag_ns[1 - s]) as f64
        * 1e-9;
    let budget = exit.map_or(0, |e| {
        // One flow interval per replenishment, also bounded by what can
        // actually clear the queue before the operating boundary.
        let clear = (e.rate * available - e.ahead).max(0.);
        let room = if other > 0 {
            (clear - other as f64).max(0.)
        } else {
            clear
        };
        e.flow.min(room).floor() as i64
    });
    budget.saturating_add(other.saturating_neg().max(0))
}

pub(crate) fn planned_limit(
    i: &ControlInputs<'_>,
    c: &LocalContinuation,
    f: &Fair,
    s: usize,
    held: i64,
    opposite_price: i64,
    old: Option<&OrderBelief>,
) -> i64 {
    let reverse = 1 - s;
    let service = distance(i, reverse, opposite_price).and_then(|d| {
        exit(
            f,
            reverse,
            d,
            old.filter(|o| o.price_ticks == opposite_price && o.resting && !o.command_pending),
        )
    });
    capacity(i, c, f, s, held, service)
}

pub(crate) fn assess(
    i: &ControlInputs<'_>,
    c: &LocalContinuation,
    f: &Fair,
    old: [Option<&OrderBelief>; 2],
    limits: [i64; 2],
    cash: f64,
    wealth: f64,
) -> Result<(f64, [SideRisk; 2])> {
    let q = i.inventory_lots;
    let [low, high] = i.reachable_inventory_lots;
    if low > q || high < q || f.horizon_ns <= f.lag_ns || !cash.is_finite() {
        return Err("invalid risk coordinates".into());
    }
    let gross = q.unsigned_abs() as f64 + high as f64 - low as f64;
    let spare = i.joint_extra_lots.max(0) as f64;
    let margin_pressure = gross / (gross + spare).max(1.);
    let rate = (f.horizon_qv * 1e9 / f.horizon_ns as f64).max(f.error_rate);
    let cancel = f
        .timing
        .iter()
        .find(|t| t.operation == 1)
        .ok_or("missing cancellation timing")?;
    if !(f.mid_mse > 0. && f.mid_mse.is_finite() && f.price_mse.is_finite() && f.price_mse >= 0.) {
        return Err("invalid paired sizing losses".into());
    }
    let relative_loss = f.price_mse / f.mid_mse;
    let cancel_var = (cancel.expected_qv + cancel.shift_variance).max(rate * cancel.mean_ns as f64 * 1e-9);
    let mut timing_risk = [0.; 2];
    for s in 0..2 {
        let operation = if old[s].is_some() { 2 } else { 0 };
        let clock = f
            .timing
            .iter()
            .find(|t| t.operation == operation)
            .ok_or("missing side timing")?;
        let timing_variance =
            |t: &super::fair::Timing| (t.expected_qv + t.shift_variance).max(rate * t.mean_ns as f64 * 1e-9);
        timing_risk[s] = timing_variance(clock);
    }
    let horizon = f.horizon_ns as f64 * 1e-9;
    let spread = (i.touch.ask_ticks - i.touch.bid_ticks) as f64 * 0.5;
    let mut center = f.price;
    let sides = [0usize, 1].map(|s| {
        let r = 1 - s;
        let held = old[s].map_or(0, |o| o.remaining_lots);
        let reverse = match old[r] {
            Some(o) if o.resting && !o.command_pending && !o.awaiting_rank() => {
                distance(i, r, o.price_ticks).and_then(|d| exit(f, r, d, Some(o)))
            }
            Some(_) => None,
            None => exit(f, r, 0, None),
        };
        let selection = i.feedback.at(s, i.now_ns, f);
        let exposed = if s == 0 {
            high.max(0)
        } else {
            low.saturating_neg().max(0)
        } as f64;
        let bound = limits[s].max(1) as f64;
        let utilization = (exposed / bound).clamp(0., 1.);
        // One exchange lot regularizes the barrier at exact capacity.
        let barrier = utilization.powi(2) / (1. - utilization + 1. / bound);
        let paired = (high as f64 - q as f64).min(q as f64 - low as f64);
        let pressure = barrier + margin_pressure + paired / bound + (1. - f.weight).max(0.);
        let curvature = cash / wealth * (1. + pressure);
        let reducing = if s == 0 { q < 0 } else { q > 0 };
        let release =
            reverse.map(|e| ((exposed.max(1.) + e.ahead) / e.rate).max(i.holding_by_side[s].unwrap_or(0.)));
        let tail_rate = f.downside_mse[s] * 2. / horizon;
        let variance = rate.max(tail_rate);
        if q != 0 && !reducing {
            // Missing exit evidence disallows additions. Use the supported
            // operating window to stress existing exposure until it returns.
            let time = release
                .unwrap_or_else(|| c.operating_end_ns.saturating_sub(c.table_ns(i.now_ns)) as f64 * 1e-9);
            center -= q as f64 * curvature * variance * time;
        }
        let directional = (2. * f.side_lag_qv[s])
            .max(variance * f.side_lag_ns[s] as f64 * 1e-9)
            .sqrt();
        // Replace the symmetric sampling component by the larger directional
        // estimate. Do not add the same impact uncertainty to itself.
        let shared = (f.uncertainty_ticks.powi(2) - (f.weight * f.impact_se_ticks).powi(2)).max(0.);
        let uncertainty = (shared + (2. * f.weight * f.side_impact_se_ticks[s]).powi(2))
            .sqrt()
            .max(f.uncertainty_ticks);
        let entry_var = directional.powi(2).max(timing_risk[s]);
        let latency_ticks = entry_var.max(cancel_var).sqrt();
        let market_width = 0.5_f64
            .max(spread)
            .max(uncertainty)
            .max(latency_ticks)
            .max((2. * f.downside_mse[s]).sqrt());
        let inventory_width = if reducing {
            0.
        } else {
            // Marginal cost of one lot, plus the reachable unbooked tail.
            let unbooked = (exposed - q.unsigned_abs() as f64).max(0.);
            curvature * variance * release.unwrap_or(0.) * (0.5 + unbooked)
        };
        let half_width = market_width + inventory_width + selection.premium_ticks;
        // Quantity uses a risk norm, independent of which component binds
        // the price. Entry and later withdrawal are separate latency legs.
        // Scale market exposure by relative paired loss, without adding
        // another copy of the same realized forecast MSE.
        let reference = spread.max(0.5);
        let market_var = (f.horizon_qv * relative_loss).max(2. * f.downside_mse[s]);
        let size_risk_ticks = (reference.powi(2) + uncertainty.powi(2) + market_var + entry_var + cancel_var)
            .sqrt()
            + inventory_width
            + selection.premium_ticks;
        let size_factor = reference / size_risk_ticks;
        SideRisk {
            selection,
            curvature,
            reverse_lots_per_second: reverse.map(|e| e.rate),
            queue_ahead: reverse.map(|e| e.ahead),
            release_seconds: release,
            exit_limit_lots: capacity(i, c, f, s, held, reverse),
            market_width,
            uncertainty_ticks: uncertainty,
            latency_ticks,
            cancel_ticks: cancel_var.sqrt(),
            relative_loss,
            size_risk_ticks,
            margin_pressure,
            reachable_lots: exposed,
            utilization,
            downside_rate: tail_rate,
            inventory_width,
            half_width,
            size_factor,
        }
    });
    if !center.is_finite()
        || sides.iter().any(|s| {
            !s.half_width.is_finite()
                || !s.size_risk_ticks.is_finite()
                || !s.relative_loss.is_finite()
                || !(0. ..=1.).contains(&s.size_factor)
                || !s.curvature.is_finite()
                || s.release_seconds.is_some_and(|v| !v.is_finite())
        })
    {
        return Err("nonfinite side risk".into());
    }
    Ok((center, sides))
}
