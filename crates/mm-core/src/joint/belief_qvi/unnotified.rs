//! Unnotified pure public market events as a Poisson measure (#96).
//!
//! A physical event whose only effects are a coordinate shift (the Hawkes
//! memory jump) and a later public notification used to become one discrete
//! pending item per occurrence. With a public delay of tens of milliseconds
//! and tens of events per second, the pending sequences grow as
//! (1 + event types)^steps and no finite cap holds them.
//!
//! For those events a branch carries, per public label k, the mean m_k of
//! the number of notifications in flight and C_k, the expected total
//! coordinate contribution of those in-flight events (already included in
//! the branch's mean coordinates). Given the branch's rates λ_k (evaluated
//! at its mean state) and an exponential delivery rate ν:
//!   occurrence over dt:   m_k += λ_k dt,  C_k += λ_k dt·shift_k,  x += λ_k dt·shift_k
//!   decay over dt:        C_k decays with the coordinate's own linear drift
//!   silence over dt:      likelihood exp(−m_k d); x −= d·C_k; C_k, m_k *= exp(−ν dt)
//!                         where d = 1 − exp(−ν dt)
//!   notification of k:    likelihood ν m_k;  x += C_k / m_k;  m_k, C_k unchanged
//! These are the exact conditional updates of an M/M/∞ in-flight count with
//! Poisson arrivals (thinning under silence; a size-biased Poisson minus the
//! departed item is the same Poisson).
//!
//! What is exact and what is projected. The Hawkes intensity is linear in
//! the memory (`hawkes::Memory::rates`: baseline(features) + Σ A·h), so the
//! unconditional mean memory and mean rates are exact in the memory. The
//! projection is in the conditioning: the true in-flight counts are
//! clustered, not independent Poisson, so the exact arrival update is
//! Cov(x, N_k)/E[N_k]; the difference from C_k/m_k has no certified sign or
//! magnitude. The coordinate covariance created by the
//! random count is not carried, and a seed starts with an empty measure
//! (a transient of about one delivery time).
//! Events with fills, completions, order or mode changes, wealth, guards on
//! a changed order state, or a phase-type delay stay discrete pending items.
use super::*;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnnotifiedPublic {
    pub label: String,
    /// Poisson mean of the notifications of this label still in flight.
    pub mean: f64,
    /// Expected total contribution of those events to each coordinate.
    pub contribution: Vec<(usize, f64)>,
}

#[derive(Clone, Copy)]
pub(super) struct PublicThinning {
    pub(super) retained: f64,
    pub(super) departed: f64,
    pub(super) no_receipt: f64,
    pub(super) some_receipt: f64,
}

pub(super) struct PurePublic<'a> {
    pub(super) label: &'a str,
    pub(super) shift: Vec<(usize, f64)>,
}

fn zero(field: &Affine) -> bool {
    field.intercept == 0.0
        && field.nonlinear.is_empty()
        && field.coefficients.iter().all(|c| *c == 0.0)
}

impl JointBranch {
    pub(super) fn validate_unnotified(&self, prefix: usize, dimension: usize) -> Result<()> {
        if self
            .unnotified
            .windows(2)
            .any(|w| w[0].label >= w[1].label)
            || self.unnotified.iter().any(|u| {
                u.label.is_empty()
                    || !u.mean.is_finite()
                    || u.mean < 0.0
                    || u.contribution.windows(2).any(|w| w[0].0 >= w[1].0)
                    || u
                        .contribution
                        .iter()
                        .any(|(axis, c)| *axis < prefix || *axis >= dimension || !c.is_finite())
            })
        {
            return Err("invalid unnotified public measure".into());
        }
        Ok(())
    }
    fn unnotified_entry(&mut self, label: &str) -> &mut UnnotifiedPublic {
        let index = match self
            .unnotified
            .binary_search_by(|u| u.label.as_str().cmp(label))
        {
            Ok(index) => index,
            Err(index) => {
                self.unnotified.insert(
                    index,
                    UnnotifiedPublic {
                        label: label.to_owned(),
                        mean: 0.0,
                        contribution: Vec::new(),
                    },
                );
                index
            }
        };
        &mut self.unnotified[index]
    }
    /// Occurrences of a pure public event at `rate` over `dt`.
    pub(super) fn unnotified_occur(&mut self, event: &PurePublic<'_>, expected: f64) {
        for (axis, shift) in &event.shift {
            self.state.coordinates[*axis] += expected * shift;
        }
        let entry = self.unnotified_entry(event.label);
        entry.mean += expected;
        for (axis, shift) in &event.shift {
            match entry.contribution.binary_search_by(|c| c.0.cmp(axis)) {
                Ok(i) => entry.contribution[i].1 += expected * shift,
                Err(i) => entry.contribution.insert(i, (*axis, expected * shift)),
            }
        }
    }
    /// A fraction `departed` of every in-flight notification leaves. Under
    /// observed silence that is evidence against those events (the mean
    /// coordinates lose their contribution); under an unobserved interval
    /// they were delivered unseen and the coordinates keep it.
    pub(super) fn apply_public_thinning(
        &mut self,
        thinning: PublicThinning,
        observed_silence: bool,
    ) -> Result<()> {
        if observed_silence {
            self.mass = positive_product(self.mass, thinning.no_receipt)?;
        }
        for entry in &mut self.unnotified {
            for (axis, contribution) in &mut entry.contribution {
                if observed_silence {
                    self.state.coordinates[*axis] -= thinning.departed * *contribution;
                }
                *contribution *= thinning.retained;
            }
            entry.mean = positive_product(entry.mean, thinning.retained)?;
        }
        self.unnotified.retain(|u| u.mean > 0.0);
        Ok(())
    }
    /// The expected contributions follow their coordinates' own linear drift.
    pub(super) fn unnotified_decay(&mut self, f: &FlowSpec, dt: f64) {
        for entry in &mut self.unnotified {
            for (axis, contribution) in &mut entry.contribution {
                *contribution *= (f.drift[*axis].coefficients[*axis] * dt).exp();
            }
        }
    }
    /// One notification of `label` arrived: the departed event is one more
    /// than the Poisson count, so the coordinates gain one mean contribution.
    /// Returns the in-flight mean (the likelihood factor besides ν).
    ///
    /// The measure was accumulated at one hypothesis' rates, so the branch
    /// must be a point on theta: with several hypotheses of positive mass
    /// one shared mean would be the wrong conditional mean for each of them.
    pub(super) fn unnotified_arrive(&mut self, label: &str) -> Result<Option<f64>> {
        let Ok(index) = self
            .unnotified
            .binary_search_by(|u| u.label.as_str().cmp(label))
        else {
            return Ok(None);
        };
        let entry = &self.unnotified[index];
        if !(entry.mean > 0.0) {
            return Ok(None);
        }
        if self
            .theta
            .probabilities()?
            .iter()
            .filter(|p| **p > 0.0)
            .count()
            != 1
        {
            return Err(
                "unnotified public measure on a branch with several theta hypotheses".into(),
            );
        }
        let mean = entry.mean;
        for (axis, contribution) in entry.contribution.clone() {
            self.state.coordinates[axis] += contribution / mean;
        }
        Ok(Some(mean))
    }
    pub(super) fn unnotified_total(&self) -> f64 {
        self.unnotified.iter().map(|u| u.mean).sum()
    }
}

impl Model {
    /// Whether physical event `event` from branch `b` under hypothesis `i`
    /// is a pure public market event (module doc), with its coordinate shift.
    pub(super) fn pure_public<'a>(
        &self,
        law: &'a JointLaw,
        b: &JointBranch,
        event: usize,
        i: usize,
    ) -> Result<Option<PurePublic<'a>>> {
        let e = &law.events[event];
        let Some(label) = e.public_label.as_deref() else {
            return Ok(None);
        };
        let phases = &law.delivery.hypotheses[i];
        if law.path_risk.is_some()
            || b.path_risk.is_some()
            || !e.fill_legs.is_empty()
            || e.completion.is_some()
            || phases.initial.len() != 1
            || phases.public_rates.len() != 1
            || e.destination_slots.len() != b.order_keys.len()
            || e.destination_commands.len() != b.commands.len()
            || e
                .destination_slots
                .iter()
                .enumerate()
                .any(|(slot, source)| match source {
                    Some(index) => *index != slot,
                    None => b.order_keys[slot].is_some(),
                })
            || e
                .destination_commands
                .iter()
                .enumerate()
                .any(|(command, source)| *source != Some(command))
        {
            return Ok(None);
        }
        let flow = self.joint_flow(&b.state, &e.flow)?;
        let mark = flow
            .observations
            .iter()
            .find(|m| m.label == e.label)
            .ok_or("joint physical mark missing")?;
        let reset = &mark.reset;
        if reset.mode != b.state.mode
            || reset.scale.iter().any(|s| *s != 1.0)
            || reset.couplings.iter().flatten().any(|c| *c != 0.0)
            || !mark.wealth[i].iter().all(zero)
            || mark.kernel[i]
                .iter()
                .enumerate()
                .any(|(j, rate)| j != i && !zero(rate))
        {
            return Ok(None);
        }
        let mut shift = Vec::new();
        for (axis, value) in reset.shift.iter().enumerate() {
            if *value == 0.0 {
                continue;
            }
            // The shifted coordinate must decay by its own linear drift.
            let drift = &flow.drift[axis];
            if axis < self.hidden_states - 1
                || !drift.nonlinear.is_empty()
                || drift
                    .coefficients
                    .iter()
                    .enumerate()
                    .any(|(other, c)| other != axis && *c != 0.0)
                || !zero(&flow.variance[axis])
                || flow.factors.iter().any(|f| f.loadings[axis] != 0.0)
            {
                return Ok(None);
            }
            shift.push((axis, *value));
        }
        Ok(Some(PurePublic { label, shift }))
    }
    /// Exact thinning of the in-flight measure of `b` over `dt` under
    /// hypothesis `i`: each of its Poisson(`m`) notifications is delivered
    /// independently at the public rate `nu`, so a fraction
    /// `d = 1 - exp(-nu dt)` departs, the count left is Poisson(`m (1 - d)`)
    /// and no notification at all is delivered with probability
    /// `exp(-m d)`. Compute both sides of each pair directly so subtraction
    /// from one does not erase a small positive retention or arrival.
    pub(super) fn unnotified_thinning(
        &self,
        law: &JointLaw,
        b: &JointBranch,
        i: usize,
        dt: f64,
    ) -> Result<PublicThinning> {
        let rate = law.delivery.hypotheses[i]
            .public_rates
            .first()
            .copied()
            .unwrap_or(0.0);
        let clock = positive_product(rate, dt)?;
        let retained = (-clock).exp();
        let departed = -(-clock).exp_m1();
        let departing_mean = positive_product(b.unnotified_total(), departed)?;
        let no_receipt = (-departing_mean).exp();
        let some_receipt = -(-departing_mean).exp_m1();
        if retained <= 0.0
            || no_receipt <= 0.0
            || clock > 0.0 && departed == 0.0
            || departing_mean > 0.0 && some_receipt == 0.0
        {
            return Err("unnotified delivery clock loses positive support".into());
        }
        Ok(PublicThinning {
            retained,
            departed,
            no_receipt,
            some_receipt,
        })
    }
    /// Apply the existing-message clock before the physical point row.
    /// With coverage, this returns the unnormalized no-public-receipt atom.
    pub(super) fn apply_existing_public_clock(
        &self,
        law: &JointLaw,
        source: &mut JointBranch,
        hidden: usize,
        dt: f64,
        observed_silence: bool,
    ) -> Result<()> {
        if source.unnotified.is_empty() {
            return Ok(());
        }
        let thinning = self.unnotified_thinning(law, source, hidden, dt)?;
        source.apply_public_thinning(thinning, observed_silence)
    }

    /// Rate of public notifications from the unnotified measure.
    pub(super) fn unnotified_rate(&self, law: &JointLaw, b: &JointBranch, i: usize) -> f64 {
        let total = b.unnotified_total();
        if total == 0.0 {
            return 0.0;
        }
        law.delivery.hypotheses[i]
            .public_rates
            .first()
            .copied()
            .unwrap_or(0.0)
            * total
    }
}
