//! Continuous self-financing gain, stopped at the first nonpositive mark.
//! Jump P&L remains in the physical jump reward, not in this integral.
use super::*;
use crate::joint::belief_qvi::{FlowSpec, JointMarkWealth, enclosure::GlobalPhysicalDomain};

#[derive(Clone, Copy)]
pub(super) struct Rates {
    drift: Interval,
    variance: f64,
}

impl Rates {
    fn zero() -> Self {
        Self {
            drift: Interval::point(0.0),
            variance: 0.0,
        }
    }

    fn for_flow(
        flow: &FlowSpec,
        mark: &JointMarkWealth,
        lots: i64,
        field: impl Fn(&Affine) -> Option<Interval>,
    ) -> Option<Self> {
        if lots == 0 {
            return Some(Self::zero());
        }
        let axis = mark.mark_axis;
        let q = crate::risk::integer_interval(lots.into())
            .mul(Interval::point(mark.tick_lot_value))
            .ok()?;
        let drift = q.mul(field(flow.drift.get(axis)?)?).ok()?;
        let mut v = field(flow.variance.get(axis)?)?;
        if v.lower < 0.0 {
            return None;
        }
        for factor in &flow.factors {
            let l = Interval::point(*factor.loadings.get(axis)?);
            if l.upper == 0.0 {
                continue;
            }
            let vf = field(&factor.variance)?;
            if vf.lower < 0.0 {
                return None;
            }
            v = v.add(l.mul(l).ok()?.mul(vf).ok()?).ok()?;
        }
        let abs = Interval::point(q.lower.abs().max(q.upper.abs()));
        Some(Self {
            drift,
            variance: v.mul(abs).ok()?.mul(abs).ok()?.upper,
        })
    }

    /// Ranges over the hidden inventory and all physically unbounded axes.
    pub(super) fn on_modes(
        kernel: &JointKernel<'_>,
        flow: &str,
        mark: &JointMarkWealth,
        modes: impl Iterator<Item = usize>,
    ) -> Option<Self> {
        let mut domain = GlobalPhysicalDomain::new(kernel.model);
        let mut all = Self::zero();
        for mode in modes {
            let f = kernel.model.joint_mode_flow(mode, flow).ok()?;
            if f.scheduled.is_some() {
                return None;
            }
            for theta in 0..kernel.model.hidden_states {
                domain.select(theta);
                let r = Self::for_flow(f, mark, kernel.law.catalog[mode].inventory_lots, |v| {
                    domain.range(v)
                })?;
                all.drift.lower = all.drift.lower.min(r.drift.lower);
                all.drift.upper = all.drift.upper.max(r.drift.upper);
                all.variance = all.variance.max(r.variance);
            }
        }
        Some(all)
    }

    pub(super) fn local(
        flow: &FlowSpec,
        mark: &JointMarkWealth,
        lots: i64,
        tube: &[Interval],
        axes: &[usize],
    ) -> Option<Self> {
        Self::for_flow(flow, mark, lots, |v| {
            match v.enclose_with_unbounded_axes(tube, axes).ok()? {
                FieldEnclosure::Known(x) => Some(x),
                FieldEnclosure::Unknown(_) => None,
            }
        })
    }

    /// w is the pathwise survival times packet intensity on the process with
    /// receipts suppressed; evidence encloses E[w]. For the stopped integral
    /// M, E[M]=0 and E[M^2]<=v*t. Centering w gives the half-width bound.
    pub(super) fn weighted(self, t: f64, w: Interval, evidence: Interval) -> Option<Interval> {
        self.drift.validate().ok()?;
        w.validate().ok()?;
        evidence.validate().ok()?;
        if !t.is_finite()
            || t < 0.0
            || !self.variance.is_finite()
            || self.variance < 0.0
            || w.upper < 0.0
            || evidence.upper < 0.0
        {
            return None;
        }
        // Receipt intensities and their expectations are nonnegative. Outward
        // rounding can place the lower endpoint one ulp below zero.
        let w = Interval {
            lower: w.lower.max(0.0),
            upper: w.upper,
        };
        let evidence = Interval {
            lower: evidence.lower.max(w.lower),
            upper: evidence.upper.min(w.upper),
        };
        evidence.validate().ok()?;
        let dt = Interval::point(t);
        let drift = Interval {
            lower: self.drift.lower.min(0.0),
            upper: self.drift.upper.max(0.0),
        }
        .mul(dt)
        .ok()?
        .mul(evidence)
        .ok()?;
        let width = Interval::point(w.upper)
            .sub(Interval::point(w.lower))
            .ok()?;
        if width.upper == 0.0 || self.variance == 0.0 || t == 0.0 {
            return Some(drift);
        }
        let sd = Interval::point(self.variance)
            .mul(dt)
            .ok()?
            .upper
            .sqrt()
            .next_up();
        let mut weight_sd = width.mul(Interval::point(0.5)).ok()?.upper;
        // E[(w-l)(u-w)] >= 0 gives Var(w) <= (u-Ew)(Ew-l).
        // An overflow in this optional refinement leaves the range bound intact.
        if let Ok(v) = Interval::point(w.upper).sub(Interval::point(evidence.lower))
            .and_then(|a| a.mul(Interval::point(evidence.upper).sub(Interval::point(w.lower))?))
        {
            let cap = if v.upper == 0.0 { 0.0 } else { v.upper.sqrt().next_up() };
            weight_sd = weight_sd.min(cap);
        }
        let err = Interval::point(weight_sd)
            .mul(Interval::point(sd))
            .ok()?
            .upper;
        drift
            .add(Interval {
                lower: -err,
                upper: err,
            })
            .ok()
    }

    /// With predictable slot birth rate <= B and bursts <= k, cumulative
    /// births J satisfy E[J]<=Bt and E[J^2]<= (Bt)^2+kBt by compensation
    /// of 2 J_- dJ + (dJ)^2. Receipt weight is <= slot_rate*(initial+J).
    pub(super) fn weighted_delivery(self, t: f64, initial: usize, burst: usize,
        births_per_second: Interval, slot_rate: f64, evidence: Interval) -> Option<Interval> {
        self.drift.validate().ok()?;
        births_per_second.validate().ok()?;
        evidence.validate().ok()?;
        if !t.is_finite()
            || t < 0.0
            || !self.variance.is_finite()
            || self.variance < 0.0
            || births_per_second.upper < 0.0
            || !slot_rate.is_finite()
            || slot_rate < 0.0
            || evidence.upper < 0.0
        {
            return None;
        }
        // These are nonnegative quantities. Outward arithmetic may put a
        // lower endpoint below zero even when the physical value is zero.
        let births_per_second = Interval {
            lower: births_per_second.lower.max(0.0),
            upper: births_per_second.upper,
        };
        let evidence = Interval {
            lower: evidence.lower.max(0.0),
            upper: evidence.upper,
        };
        let time = Interval::point(t);
        let count = |n: usize| crate::risk::integer_interval(n as i128);
        let births = births_per_second.mul(time).ok()?;
        let total = count(initial).add(births).ok()?;
        let n2 = total.mul(total).ok()?.add(count(burst).mul(births).ok()?).ok()?;
        let m2 = Interval::point(self.variance).mul(time).ok()?;
        // Cauchy-Schwarz needs no independence of the stopped integral and count.
        let error = n2.mul(m2).ok()?.upper.sqrt().next_up();
        let radius = Interval::point(slot_rate).mul(Interval::point(error)).ok()?.upper;
        Interval { lower: self.drift.lower.min(0.0), upper: self.drift.upper.max(0.0) }
            .mul(time).ok()?.mul(evidence).ok()?
            .add(Interval { lower: -radius, upper: radius }).ok()
    }
}
