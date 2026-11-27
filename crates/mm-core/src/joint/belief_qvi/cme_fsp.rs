//! Finite-state projection of the stationary, no-receipt part of the joint kernel.
//!
//! The returned mass is unnormalized. A separate absorbing state records the
//! first exit from the chosen support and another records the first receipt.
//! Continuous motion and rate/reset arithmetic that cannot be enclosed are
//! outside this operator's domain.
use super::*;
use qvi::cell_enclosure::Interval;
use std::collections::BTreeMap;
use std::sync::Arc;
mod slot_moment;
mod coupled_clock;
mod command_support;
pub use slot_moment::SlotMoment;
pub use command_support::CommandSupport;

impl JointLaw {
    pub(super) fn sweep_slot_bound(&self, mode: usize, side: i8) -> Option<u32> {
        use super::super::parametric::{OrderPending, SideState};
        let orders = self.catalog.get(mode)?.sides.iter().filter(|(s, order)| {
            *s == side && matches!(order, SideState::Order { pending, .. } if !matches!(pending, OrderPending::Reduce(_)))
        }).count();
        u32::try_from(orders).ok()?.checked_add(1)
    }
}

impl PhysicalEventBinding {
    pub(super) fn delivery_slot_births(&self) -> Option<usize> {
        self.fill_legs
            .len()
            .checked_add(usize::from(self.completion.is_some()))?
            .checked_add(usize::from(self.public_label.is_some()))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ContinuousLeg {
    Stationary,
    RoundedEndpoint,
    ExactAdditive,
}

pub(super) fn public_rate_range(law: &JointLaw) -> Option<Interval> {
    let first = law.delivery.hypotheses.first()?.public_rates[0];
    Some(law.delivery.hypotheses.iter().fold(Interval::point(first), |range, theta| {
        let rate = theta.public_rates[0];
        Interval { lower: range.lower.min(rate), upper: range.upper.max(rate) }
    }))
}

fn probability_power(mut base: Interval, mut count: u32) -> Result<Interval> {
    let mut product = Interval::point(1.0);
    while count > 0 {
        if count & 1 != 0 {
            product = probability(product.mul(base)?)?;
        }
        count >>= 1;
        if count > 0 {
            base = probability(base.mul(base)?)?;
        }
    }
    Ok(product)
}

/// The two pointwise masses common to all Bernoulli(p) are l and 1-u.
/// Choose a representable parameter, then certify the mass ratio again.
fn common_bernoulli(p: Interval) -> Result<(f64, Interval)> {
    let one = Interval::point(1.0);
    if p.lower == p.upper {
        return Ok((p.lower, one));
    }
    let q = if p.upper == 1.0 {
        1.0
    } else {
        p.lower / (p.lower + (1.0 - p.upper))
    };
    let absent = || one.sub(Interval::point(p.upper))?.div_positive(one.sub(Interval::point(q))?);
    let present = || Interval::point(p.lower).div_positive(Interval::point(q));
    let lower = match q {
        0.0 => absent()?.lower,
        1.0 => present()?.lower,
        _ => present()?.lower.min(absent()?.lower),
    };
    Ok((q, Interval::point(lower.clamp(0.0, 1.0))))
}

/// The notification state used by the Markov generator. Physical occurrence
/// times are deliberately excluded because the projection integrates them out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionalCmeNotification {
    pub event: PhysicalEventReference,
    pub phase: usize,
    pub public_range: Option<(u64, u64)>,
    pub public_received: bool,
    pub public_lost: bool,
    pub completion: Option<PendingCommandCompletion>,
    pub fills: Vec<PendingFillLeg>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionalCmeState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<std::sync::Arc<super::super::parametric::CatalogState>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory_atoms: Option<i64>,
    pub theta: ThetaMeasure,
    pub path_risk: Option<crate::risk::PathRiskState>,
    pub state: State,
    pub pending: Vec<ConditionalCmeNotification>,
    pub order_keys: Vec<Option<JointOrderBinding>>,
    pub commands: Vec<JointCommandBinding>,
    pub command_effects: Vec<CommandEffect>,
    pub order_priority: Vec<Option<u64>>,
    pub next_priority: u64,
    pub accrued_wealth: f64,
    pub wealth_is_mean: bool,
    pub accrued_wealth_bounds: Interval,
    pub covariance: Option<BranchCovariance>,
    pub unnotified: Vec<UnnotifiedPublic>,
    pub mass: Interval,
}

impl ConditionalCmeState {
    /// Restore the Markov sufficient state after integrating occurrence times.
    /// Delivery rates use the phase. The occurrence timestamp is diagnostic.
    pub(crate) fn into_branch(self, mass: f64, diagnostic_time: f64) -> JointBranch {
        JointBranch {
            execution: self.execution,
            inventory_atoms: self.inventory_atoms,
            mass,
            theta: self.theta,
            path_risk: self.path_risk,
            state: self.state,
            pending: self
                .pending
                .into_iter()
                .map(|pending| PendingNotification {
                    event: pending.event,
                    phase: pending.phase,
                    occurred_at: diagnostic_time,
                    public_range: pending.public_range,
                    public_received: pending.public_received,
                    public_lost: pending.public_lost,
                    completion: pending.completion,
                    fills: pending.fills,
                })
                .collect(),
            order_keys: self.order_keys,
            commands: self.commands,
            command_effects: self.command_effects,
            order_priority: self.order_priority,
            next_priority: self.next_priority,
            accrued_wealth: self.accrued_wealth,
            wealth_is_mean: self.wealth_is_mean,
            accrued_wealth_bounds: self.accrued_wealth_bounds,
            covariance: self.covariance,
            unnotified: self.unnotified,
        }
    }

    pub(crate) fn from_branch(branch: JointBranch, mass: Interval) -> Self {
        Self {
            execution: branch.execution,
            inventory_atoms: branch.inventory_atoms,
            theta: branch.theta,
            path_risk: branch.path_risk,
            state: branch.state,
            pending: branch
                .pending
                .into_iter()
                .map(|pending| ConditionalCmeNotification {
                    event: pending.event,
                    phase: pending.phase,
                    public_range: pending.public_range,
                    public_received: pending.public_received,
                    public_lost: pending.public_lost,
                    completion: pending.completion,
                    fills: pending.fills,
                })
                .collect(),
            order_keys: branch.order_keys,
            commands: branch.commands,
            command_effects: branch.command_effects,
            order_priority: branch.order_priority,
            next_priority: branch.next_priority,
            accrued_wealth: branch.accrued_wealth,
            wealth_is_mean: branch.wealth_is_mean,
            accrued_wealth_bounds: branch.accrued_wealth_bounds,
            covariance: branch.covariance,
            unnotified: branch.unnotified,
            mass,
        }
    }
}

/// Probability of reaching a declared Markov boundary before the first receipt
/// or review horizon. The boundary is evaluated on every reachable state and
/// is absorbing, so a later return to a safe state cannot erase the event.
#[derive(Debug, Clone)]
pub struct ConditionalCmeFirstHit {
    pub kernel_version: String,
    pub boundary_version: String,
    pub hit: Interval,
    /// Shared state dictionary. For a boundary event it identifies the state at
    /// absorption; for a receipt it identifies the pre-receipt state (not an
    /// observable revelation of that state).
    pub states: Vec<ConditionalCmeState>,
    pub stopped_events: Vec<ConditionalCmeStoppedEvent>,
    pub escaped: Interval,
    pub receipt_before_hit: Interval,
    pub poisson_tail_upper: f64,
}

#[derive(Debug, Clone)]
pub struct ConditionalCmeStoppedEvent {
    pub state_index: usize,
    pub cause: ConditionalCmeStopCause,
    /// Absolute clock = time_origin_seconds + offset, without a lossy addition.
    pub time_origin_seconds: f64,
    pub start_offset_seconds: f64,
    pub end_offset_seconds: f64,
    /// Joint mass before escape, not conditional on this cause.
    pub probability: Interval,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConditionalCmeStopCause {
    Boundary,
    PublicReceipt,
    PrivateReceipt,
    OtherReceipt,
    HorizonWithoutEvent,
}

impl ConditionalCmeFirstHit {
    /// Unconditional expected stopped payoff. `payoff` must bound the payoff
    /// throughout the time bin and over unobserved marks within its cause. It
    /// cannot treat a conditional wealth mean as a realized nonlinear payoff.
    /// `after_escape` covers *all* subsequent outcomes of omitted paths.
    pub fn stopped_payoff_bound(
        &self,
        after_escape: Option<Interval>,
        mut payoff: impl FnMut(&ConditionalCmeState, &ConditionalCmeStoppedEvent) -> Result<Interval>,
    ) -> Result<Option<Interval>> {
        let mut expectation = if self.escaped.upper == 0.0 {
            Interval::point(0.0)
        } else if let Some(value) = after_escape {
            self.escaped.mul(value)?
        } else {
            return Ok(None);
        };
        for event in &self.stopped_events {
            let state = self
                .states
                .get(event.state_index)
                .ok_or("invalid stopped state index")?;
            expectation = expectation.add(event.probability.mul(payoff(state, event)?)?)?;
        }
        Ok(Some(expectation))
    }

    /// Escaped paths may cross the boundary before their next receipt.
    pub fn probability_bound(&self) -> Result<Interval> {
        probability(self.hit.add(Interval {
            lower: 0.0,
            upper: self.escaped.upper,
        })?)
    }
}

/// First receipt mass by pre-receipt state and observable source.
#[derive(Debug, Clone)]
pub struct ConditionalCmeArrivalMass {
    pub public: Interval,
    pub private: Interval,
    pub other: Interval,
}

#[derive(Debug, Clone)]
pub struct ConditionalCmeFsp {
    pub kernel_version: String,
    pub command_support: Option<CommandSupport>,
    pub states: Vec<ConditionalCmeState>,
    pub escaped: Interval,
    /// Arrival mass before any escape. Use `arrival_probability_bound` to
    /// include paths whose subsequent behavior is outside the support.
    pub first_arrival: Interval,
    /// Upper bound on E[|accrued wealth|; escaped and still silent]. Money atoms,
    /// not a pathwise bound or an envelope for continuation or liquidation.
    pub escaped_silent_wealth_abs: Option<f64>,
    /// Upper bound for the unnormalized outstanding public, fill and terminal slot count on omitted paths.
    pub escaped_delivery_slots_upper: Option<f64>,
    pub escaped_slot_moment: Option<SlotMoment>,
    /// First-arrival mass indexed by the pre-receipt state in `states`.
    pub first_arrival_by_state: Vec<Interval>,
    pub first_arrival_by_source: Vec<ConditionalCmeArrivalMass>,
    pub poisson_tail_upper: f64,
    public_origins: Vec<Arc<[UnnotifiedPublic]>>,
    public_rate_ranges: Vec<Interval>,
}

impl ConditionalCmeFsp {
    /// Extract a common submeasure of all Bernoulli products in the endpoint
    /// clock enclosure. The residual remains on the original physical paths.
    pub(super) fn condition_public_endpoint(&mut self, horizon: Interval, silence: bool) -> Result<()> {
        if horizon.upper == 0.0 {
            return Ok(());
        }
        let one = Interval::point(1.0);
        let survive = |h| first_arrival::stopped_clock(Interval::point(h), 1.0).map(|pair| pair.0);
        if self.public_origins.len() != self.states.len() || self.public_rate_ranges.len() != self.states.len() {
            return Err("missing anonymous cohort provenance for CME endpoint".into());
        }
        let mut clocks = BTreeMap::new();
        for ((cell, origin), rates) in self.states.iter_mut().zip(self.public_origins.drain(..))
            .zip(self.public_rate_ranges.drain(..))
        {
            if cell.mass.upper == 0.0 || cell.unnotified.is_empty() || rates.upper == 0.0 {
                continue;
            }
            let clock = (rates.lower.to_bits(), rates.upper.to_bits());
            let survival = match clocks.entry(clock) {
                std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let hazard = rates.mul(horizon)?;
                    *entry.insert(probability(Interval {
                        lower: survive(hazard.upper)?.lower,
                        upper: survive(hazard.lower.max(0.0))?.upper,
                    })?)
                }
            };
            let newborn_survival = Interval { lower: survival.lower, upper: 1.0 };
            let mut common = one;
            let mut evidence = one;
            let slots = cell.unnotified.iter().try_fold(0_usize, |n, g| n.checked_add(g.count as usize))
                .and_then(|n| cell.pending.iter().try_fold(n, |n, p| {
                    n.checked_add(p.fills.len())?.checked_add(usize::from(p.completion.is_some()))?
                        .checked_add(usize::from(!p.public_received && !p.public_lost))
                }));
            let mut endpoint = Vec::new();
            let mut transfer = |mut cohort: UnnotifiedPublic, clock: Interval| -> Result<()> {
                let initial = Interval::point(cohort.presence());
                if silence && initial == one {
                    // The killed row has already integrated this clock.
                    endpoint.push(cohort);
                    return Ok(());
                }
                let available = probability(initial.mul(clock)?)?;
                let p = if silence {
                    let absent = one.sub(initial)?;
                    let quiet = probability(absent.add(available)?)?;
                    evidence = probability(evidence.mul(probability_power(quiet, cohort.count)?)?)?;
                    let tilted = |a| {
                        let a = Interval::point(a);
                        a.div_positive(absent.add(a)?)
                    };
                    probability(Interval {
                        lower: tilted(available.lower)?.lower,
                        upper: tilted(available.upper)?.upper,
                    })?
                } else {
                    available
                };
                let (q, factor) = common_bernoulli(p)?;
                cohort.presence_bits = q.to_bits();
                common = probability(common.mul(probability_power(factor, cohort.count)?)?)?;
                if q > 0.0 {
                    endpoint.push(cohort);
                }
                Ok(())
            };
            let cohort_key = |cohort: &UnnotifiedPublic| {
                (cohort.sweep, cohort.presence_bits)
            };
            for mut cohort in std::mem::take(&mut cell.unnotified) {
                if silence {
                    transfer(cohort, survival)?;
                    continue;
                }
                let inherited = origin.binary_search_by(|original| {
                    (&original.label, cohort_key(original)).cmp(&(&cohort.label, cohort_key(&cohort)))
                }).ok().map_or(0, |index| origin[index].count);
                let born = cohort.count.checked_sub(inherited).ok_or("CME anonymous cohort shrank along a latent row")?;
                if inherited > 0 {
                    let mut old = cohort.clone();
                    old.count = inherited;
                    transfer(old, survival)?;
                }
                if born > 0 {
                    if cohort.presence() != 1.0 {
                        return Err("CME anonymous birth was not an initially occupied trial".into());
                    }
                    cohort.count = born;
                    transfer(cohort, newborn_survival)?;
                }
            }
            cell.unnotified = endpoint;
            // Equal rounded parameters still describe one exchangeable cohort.
            cell.unnotified.sort_unstable_by(|a, b| {
                (&a.label, a.sweep, a.presence_bits).cmp(&(&b.label, b.sweep, b.presence_bits))
            });
            unnotified::merge_public_cohorts(&mut cell.unnotified)?;
            cell.mass = probability(cell.mass.mul(evidence)?)?;
            let keep = Interval::point(common.lower);
            let omitted = probability(cell.mass.mul(one.sub(keep)?)?)?;
            cell.mass = probability(cell.mass.mul(keep)?)?;
            if omitted.upper == 0.0 {
                continue;
            }
            self.escaped = probability(self.escaped.add(omitted)?)?;
            let abs = (!cell.wealth_is_mean).then(|| {
                cell.accrued_wealth_bounds.lower.abs().max(cell.accrued_wealth_bounds.upper.abs())
            });
            let add = |old: Option<f64>, bound: Option<Interval>| {
                Some(Interval::point(old?).add(omitted.mul(bound?).ok()?).ok()?.upper)
            };
            self.escaped_silent_wealth_abs = add(self.escaped_silent_wealth_abs, abs.map(Interval::point));
            self.escaped_delivery_slots_upper = add(self.escaped_delivery_slots_upper,
                slots.and_then(|n| i128::try_from(n).ok()).map(crate::risk::integer_interval));
            self.escaped_slot_moment = self.escaped_slot_moment.and_then(|old| {
                let slots = slots?;
                let exponent = old.exponent.min(1.0 / slots.max(1) as f64);
                old.plus(SlotMoment::frontier(exponent, slots, abs, omitted)?)
            });
        }
        Ok(())
    }
    /// Disintegrate the killed masses themselves, before choosing numerical
    /// representatives. Includes states with mass.lower == 0. The joint
    /// density has time units 1/s; only the posterior ratios are probabilities.
    pub(super) fn marked_receipt(
        &self,
        kernel: &JointKernel<'_>,
        flow: &str,
        prior: &JointPosterior,
        observation: &JointObservation,
        payload: &[(usize, f64)],
        exact_additive: bool,
    ) -> Result<projection::FilteredFspEnclosure> {
        let delivery = DeliveryPacket::decode(kernel.law, prior, observation)?;
        let label = match (delivery, observation) {
            (Some(d), _) => d.label(),
            (_, JointObservation::Other { label, .. }) => label,
            _ => return Err("not a marked receipt".into()),
        };
        let zero = Interval::point(0.0);
        let mut retained = zero;
        let mut selected = zero;
        let mut jump_wealth_density = Some(zero);
        let mut overflow = zero;
        let mut overflow_abs = Some(zero);
        let mut overflow_slots = Some(zero);
        let source_moment = self.escaped_slot_moment;
        let a = source_moment.map_or(1.0, |m| m.exponent);
        let b = if delivery.is_some() { a * 0.5 } else { a };
        let mut overflow_moment = (b > 0.0).then(|| SlotMoment::zero(b));
        let mut atoms = BTreeMap::<Vec<u8>, ConditionalCmeState>::new();
        let mut record = |next: JointBranch, mut density: Interval| -> Result<()> {
            // A nonnegative rate times path mass may round below zero at the lower endpoint.
            density.lower = density.lower.max(0.0);
            density.validate()?;
            if density.upper == 0.0 {
                return Ok(());
            }
            let id = key(&next)?;
            if let Some(atom) = atoms.get_mut(&id) {
                atom.mass = atom.mass.add(density)?;
                atom.mass.lower = atom.mass.lower.max(0.0);
            } else if atoms.len() < kernel.law.maximum_branches {
                atoms.insert(id, ConditionalCmeState::from_branch(next, density));
            } else {
                // This receipt happened. Its reset destination is outside the
                // output projection, but its density still counts in evidence.
                overflow = overflow.add(density)?;
                overflow_moment = overflow_moment.and_then(|sum| {
                    let w = next.accrued_wealth_bounds;
                    let slots = next.delivery_slot_ceiling()?;
                    sum.plus(SlotMoment::frontier(
                        sum.exponent.min(1.0 / slots.max(1) as f64),
                        slots,
                        (!next.wealth_is_mean).then_some(w.lower.abs().max(w.upper.abs())),
                        density,
                    )?)
                });
                overflow_abs = overflow_abs.and_then(|w| {
                    if next.wealth_is_mean {
                        return None;
                    }
                    let abs = next
                        .accrued_wealth_bounds
                        .lower
                        .abs()
                        .max(next.accrued_wealth_bounds.upper.abs());
                    w.add(density.mul(Interval::point(abs)).ok()?).ok()
                });
                overflow_slots = overflow_slots.and_then(|n| {
                    let slots = i128::try_from(next.delivery_slot_ceiling()?).ok()?;
                    n.add(density.mul(crate::risk::integer_interval(slots)).ok()?)
                        .ok()
                });
            }
            selected = selected.add(density)?;
            Ok(())
        };
        for state in &self.states {
            if state.mass.upper == 0.0 {
                continue;
            }
            retained = retained.add(state.mass)?;
            let b = state.clone().into_branch(1.0, prior.time);
            if b.theta.masses.iter().filter(|&&w| w > 0.0).count() != 1
                || !b.theta.masses.contains(&1.0)
            {
                return Err("CME mark lacks a unit source theta".into());
            }
            // Row construction already required exact rates and reset images
            // on every reachable source of this stationary kernel. Reuse the
            // actual enabled-mark selection, payload and destination mapping.
            if b.covariance.is_some() && !(exact_additive && payload.is_empty()) {
                return Err("unqualified Gaussian receipt row".into());
            }
            if let Some(packet) = delivery {
                let i = b
                    .theta
                    .masses
                    .iter()
                    .position(|&w| w == 1.0)
                    .ok_or("missing CME source theta")?;
                packet.visit_rates(kernel.law, &b, i, Interval::point(1.0), |owner, rate| {
                    let m = state.mass.mul(rate)?;
                    if m.upper > 0.0 {
                        record(owner.exact_destination(kernel.law, &b)?, m)?;
                    }
                    Ok(())
                })?;
                continue;
            }
            kernel.model.immediate_emissions(
                kernel.law,
                &b,
                flow,
                Some((label, payload)),
                |_, next, delta| {
                    let m = state.mass.mul(Interval::point(next.mass))?;
                    projection::add_weighted_moment(
                        &mut jump_wealth_density,
                        m,
                        Some(Interval::point(delta)),
                    );
                    record(next, m)
                },
            )?;
        }
        let escaped = Interval {
            lower: 0.0,
            upper: self.escaped.upper,
        };
        let mut abs_wealth = None;
        let mut delivery_slots = None;
        let mut marked_moment = None;
        let omitted = if escaped.upper == 0.0 {
            zero
        } else if let Some(packet) = delivery {
            let cap = packet.per_slot_cap(kernel.law);
            marked_moment = source_moment.and_then(|m| m.delivery(cap, b));
            let slots = slot_moment::tighter(
                self.escaped_delivery_slots_upper,
                source_moment.and_then(SlotMoment::slots),
            )
            .ok_or("missing delivery-slot moment after CME escape")?;
            Interval {
                lower: 0.0,
                upper: slots,
            }
            .mul(Interval::point(cap))?
        } else {
            // Command support covers the retained and omitted pre-receipt
            // physical paths. Without it, the escaped likelihood is unknown.
            let modes = || {
                self.command_support
                    .as_ref()
                    .map(|support| support.possible_modes().iter().copied())
                    .ok_or_else(|| "missing execution support after CME escape".to_string())
            };
            let modes = modes()?;
            let cap = projection::immediate_mark_rate_on(kernel.model, flow, label, modes.clone())
                .ok_or("unbounded marked density after CME escape")?;
            // An immediate command mark transports orders without creating
            // pending delivery slots.
            let cap = Interval::point(cap);
            delivery_slots = self
                .escaped_delivery_slots_upper
                .and_then(|n| cap.mul(Interval::point(n)).ok())
                .map(|v| v.upper);
            let jump = kernel.packet_jump_on(flow, label, payload, modes);
            marked_moment = source_moment.and_then(|m| m.scale(cap)).map(|m| {
                m.add_reward(jump.map(|j| Interval::point(j.lower.abs().max(j.upper.abs()))))
            });
            let omitted = escaped.mul(cap)?;
            projection::add_weighted_moment(&mut jump_wealth_density, omitted, jump);
            abs_wealth = self
                .escaped_silent_wealth_abs
                .zip(jump)
                .and_then(|(w, jump)| {
                    let before_and_jump = Interval::point(w)
                        .add(
                            escaped
                                .mul(Interval::point(jump.lower.abs().max(jump.upper.abs())))
                                .ok()?,
                        )
                        .ok()?;
                    Some(cap.mul(before_and_jump).ok()?.upper)
                });
            omitted
        };
        let density = selected.add(omitted)?;
        if density.lower <= 0.0 || retained.lower <= 0.0 {
            return Err("no positive lower bound on marked CME evidence".into());
        }
        // Source escape and reset overflow describe disjoint paths. The latter
        // is already in `selected`: add it only to the omitted-state ledger.
        let combine_moment = |source: Option<f64>, reset: Option<Interval>| {
            let source = if omitted.upper == 0.0 {
                zero
            } else {
                Interval::point(source?)
            };
            Some(source.add(reset?).ok()?.upper)
        };
        let proof = projection::FilteredFspEnclosure {
            evidence: projection::FspEvidence::Mark {
                label: label.to_owned(),
                jump_wealth_density,
                conditional_intensity: density
                    .div_positive(probability(retained.add(escaped)?)?)?,
            },
            continuation_anchor: None,
            command_support: self.command_support.as_ref()
                .map(|support| support.receipt(kernel, flow, delivery, label))
                .transpose()?,
            normalizer: density,
            omitted_delivery_slots: combine_moment(
                slot_moment::tighter(delivery_slots, marked_moment.and_then(SlotMoment::slots)),
                overflow_slots,
            ),
            omitted_abs_wealth: combine_moment(
                slot_moment::tighter(
                    abs_wealth,
                    marked_moment.and_then(|m| m.weighted_abs_wealth),
                ),
                overflow_abs,
            ),
            omitted_slot_moment: if omitted.upper == 0.0 {
                overflow_moment
            } else {
                marked_moment
                    .zip(overflow_moment)
                    .and_then(|(a, b)| a.plus(b))
            },
            retained: atoms.into_values().collect(),
            omitted_weight: Interval {
                lower: 0.0,
                upper: omitted.add(overflow)?.upper,
            },
        };
        proof.validate()?;
        Ok(proof)
    }

    /// Convert the enclosed killed law into the production filtering measure.
    /// Lower masses provide a positive numerical posterior. Its total-variation
    /// distance from the exact conditional law includes interval widths,
    /// Poisson truncation and every path escaping the reachable support.
    pub(super) fn into_transition(
        self,
        prior: &JointPosterior,
        end: f64,
        retain_silence: bool,
        unobserved: bool,
        factored_public: bool,
        no_arrival_possible: bool,
        duration: Interval,
        prior_fingerprint: String,
        flow: &str,
    ) -> Result<Option<JointTransition>> {
        let mut survival = Interval::point(0.0);
        for state in &self.states {
            survival = survival.add(state.mass)?;
        }
        if survival.lower <= 0.0 {
            return Ok(None);
        }
        let omitted = Interval {
            lower: 0.0,
            upper: self.escaped.upper,
        };
        let evidence = if unobserved || no_arrival_possible { Interval::point(1.0) } else { probability(survival.add(omitted)?)? };
        let mut branches = Vec::new();
        for state in &self.states {
            if state.mass.lower > 0.0 {
                branches.push(state.clone().into_branch(state.mass.lower, prior.time));
            }
        }
        let mut posterior = prior.with_branches(branches);
        posterior.time = end;
        let represented = normalize_joint(&mut posterior)?;
        let log_likelihood = if unobserved || no_arrival_possible { 0.0 } else { represented.min(1.0).ln() };
        if !log_likelihood.is_finite() {
            return Ok(None);
        }
        let nominal_sum = evolution::represented_mass(&posterior.branches)?;
        let mut distance = Interval::point(0.0);
        let mut nominal_branches = posterior.branches.iter();
        for state in &self.states {
            let exact = probability(state.mass.div_positive(evidence)?)?;
            let nominal = if state.mass.lower > 0.0 {
                let mass = nominal_branches
                    .next()
                    .ok_or("CME posterior support alignment failed")?
                    .mass;
                Interval::point(mass).div_positive(nominal_sum)?
            } else {
                Interval::point(0.0)
            };
            let difference = exact.sub(nominal)?;
            distance = distance.add(Interval::point(
                difference.lower.abs().max(difference.upper.abs()),
            ))?;
        }
        drop(nominal_branches);
        // Escaped paths form a separate labelled component before projection
        // back onto physical states, which cannot increase total variation.
        let escaped_posterior = probability(omitted.div_positive(evidence)?)?;
        let transition_error = distance
            .add(escaped_posterior)?
            .mul(Interval::point(0.5))?
            .upper
            .min(1.0);
        let (reported_evidence, _) =
            first_arrival::stopped_clock(Interval::point(-log_likelihood), 1.0)?;
        let evidence_difference = evidence.sub(reported_evidence)?;
        let likelihood_error = evidence_difference
            .lower
            .abs()
            .max(evidence_difference.upper.abs())
            .min(1.0);
        let support_projection = (self.escaped.upper > 0.0)
            .then(|| {
                Ok::<_, String>(JointSupportProjection {
                    upper_odds: Some(omitted.div_positive(survival)?.upper),
                    public_count_ceiling: None,
                    approximation_odds: 0.0,
                    hidden_public_escape: true,
                })
            })
            .transpose()?;
        let expected_wealth = joint_wealth(&posterior);
        let expected_wealth_error = JointOperatorError::accrued_mean_error(
            self.conditional_accrued_wealth()?, expected_wealth,
        )?;
        let first_arrival = if unobserved || factored_public { None } else if no_arrival_possible { Some(0.0) } else { Some(
            self.arrival_probability_bound()?
                .sub(Interval::point(self.first_arrival.lower))?
                .upper
                .min(1.0),
        ) };
        // Once the endpoint PGF has been tilted, its retained and omitted
        // weights enclose silence under all clocks. The raw absorbing rows
        // cannot describe the ordering of clocks omitted from those rows.
        let any_receipt_by_end = if unobserved {
            None
        } else {
            Some(first_arrival::ForwardReceiptProbability {
                prior_fingerprint,
                flow: flow.to_owned(),
                origin_seconds: prior.time,
                duration_seconds: duration,
                probability: probability(Interval::point(1.0).sub(evidence)?)?,
            })
        };
        let filtered_fsp = if retain_silence {
            let proof = projection::FilteredFspEnclosure {
                evidence: if unobserved { projection::FspEvidence::Unobserved } else { projection::FspEvidence::Silence },
                continuation_anchor: None,
                command_support: self.command_support.clone(),
                normalizer: evidence,
                retained: self.states,
                omitted_weight: omitted,
                omitted_abs_wealth: self.escaped_silent_wealth_abs,
                omitted_delivery_slots: self.escaped_delivery_slots_upper,
                omitted_slot_moment: self.escaped_slot_moment,
            };
            proof.validate()?;
            Some(proof)
        } else {
            None
        };
        Ok(Some(JointTransition {
            expected_wealth,
            posterior,
            log_likelihood,
            operator_error: JointOperatorError {
                propagation_route: None,
                observation_likelihood: Some(likelihood_error),
                marked_density_error_per_second: None,
                marked_packet_density: None,
                filtered_fsp,
                transition: Some(transition_error),
                escaped_tail: Some(escaped_posterior.upper),
                path_risk: None,
                first_arrival,
                any_receipt_by_end,
                continuous_spatial: Some(0.0),
                time_discretization: Some(0.0),
                operator_splitting: Some(0.0),
                boundary_crossing: None,
                nonpositive_mark_before_receipt: None,
                nonpositive_mark_given_silence: None,
                nonpositive_mark_at_receipt: None,
                inventory_limit_before_receipt: None,
                account_limit_before_receipt: None,
                account_limit_given_silence: None,
                account_limit_at_receipt: None,
                expected_wealth_error,
                wealth_tail: JointOperatorError::omitted_wealth_width(
                    self.escaped_silent_wealth_abs,
                    evidence,
                )?,
                roundoff: None,
                kernel_version: Some(self.kernel_version),
                // The discrete semigroup is enclosed. Continuous path risk
                // remains unknown unless every retained branch carries a
                // verified clear resource state and no path can escape.
                certified: false,
                unknown_reasons: vec![
                    "CME/FSP result does not include continuous-path or payoff certification"
                        .into(),
                    "roundoff is enclosed only inside the aggregate transition interval".into(),
                ],
            },
            support_projection,
        }))
    }

    /// Conditional first moment (not a wealth quantile) for the same no-receipt law.
    pub fn conditional_accrued_wealth(&self) -> Result<Option<Interval>> {
        let mut survival = Interval::point(0.0);
        for state in &self.states {
            survival = survival.add(state.mass)?;
        }
        if survival.lower <= 0.0 {
            return Ok(None);
        }
        let omitted = Interval {
            lower: 0.0,
            upper: self.escaped.upper,
        };
        projection::FilteredFspEnclosure::integrate_wealth(
            &self.states,
            probability(survival.add(omitted)?)?,
            omitted,
            self.escaped_silent_wealth_abs,
            Some(Interval::point(0.0)),
            |_| Ok(Some(Interval::point(0.0))),
        )
    }

    /// Enclose the probability of a first receipt, including all paths that
    /// escaped before receipt. Their later dynamics are unknown.
    pub fn arrival_probability_bound(&self) -> Result<Interval> {
        let upper = self.first_arrival.add(Interval {
            lower: 0.0,
            upper: self.escaped.upper,
        })?;
        probability(upper)
    }

    /// Enclose an event under the posterior conditioned on no receipt.
    /// Escaped paths may either satisfy or fail the predicate.
    pub fn conditional_probability_bound(
        &self,
        mut predicate: impl FnMut(&ConditionalCmeState) -> bool,
    ) -> Result<Option<Interval>> {
        let mut selected = Interval::point(0.0);
        let mut other = Interval::point(0.0);
        for state in &self.states {
            state.mass.validate()?;
            if predicate(state) {
                selected = selected.add(state.mass)?;
            } else {
                other = other.add(state.mass)?;
            }
        }
        let survival = selected.add(other)?;
        if survival.lower <= 0.0 {
            return Ok(None);
        }
        let escaped = Interval {
            lower: 0.0,
            upper: self.escaped.upper,
        };
        let total = survival.add(escaped)?;
        let lower = selected.div_positive(total)?.lower.max(0.0);
        let upper = selected
            .add(escaped)?
            .div_positive(survival)?
            .upper
            .min(1.0);
        Ok(Some(probability(Interval { lower, upper })?))
    }

    /// Bound an expectation conditional on no receipt through the horizon.
    /// The payoff must be invariant under the timestamp quotient used by this
    /// projection. `escaped_payoff` must enclose the payoff for every escaped
    /// path that can remain unobserved, including its subsequent evolution.
    /// Return None when no positive lower bound on survival is available.
    pub fn conditional_expectation_bound(
        &self,
        escaped_payoff: Interval,
        mut payoff: impl FnMut(&ConditionalCmeState) -> Result<Interval>,
    ) -> Result<Option<Interval>> {
        if self.states.iter().any(|state| {
            state.wealth_is_mean
                || state.accrued_wealth_bounds != Interval::point(state.accrued_wealth)
        }) {
            return Ok(None);
        }
        self.expectation_with_rewards(escaped_payoff, false, &mut payoff)
    }

    /// Add the conditional first moment of accrued wealth to a continuation
    /// evaluated on the physical state. The continuation must be invariant
    /// under historical accrued wealth. The escape interval covers the total
    /// wealth and continuation on all omitted no-receipt paths.
    pub fn conditional_value_bound(
        &self,
        escaped_value: Interval,
        mut continuation: impl FnMut(&ConditionalCmeState) -> Result<Interval>,
    ) -> Result<Option<Interval>> {
        self.expectation_with_rewards(escaped_value, true, &mut continuation)
    }

    fn expectation_with_rewards(
        &self,
        escaped_payoff: Interval,
        include_reward: bool,
        payoff: &mut impl FnMut(&ConditionalCmeState) -> Result<Interval>,
    ) -> Result<Option<Interval>> {
        escaped_payoff.validate()?;
        let mut represented = Interval::point(0.0);
        let mut numerator = Interval::point(0.0);
        for state in &self.states {
            state.mass.validate()?;
            represented = represented.add(state.mass)?;
            let mut value = payoff(state)?;
            if include_reward {
                value = value.add(state.accrued_wealth_bounds)?;
            }
            numerator = numerator.add(state.mass.mul(value)?)?;
        }
        if represented.lower <= 0.0 {
            return Ok(None);
        }
        let omitted = Interval {
            lower: 0.0,
            upper: self.escaped.upper,
        };
        let denominator = represented.add(omitted)?;
        numerator = numerator.add(omitted.mul(escaped_payoff)?)?;
        Ok(Some(numerator.div_positive(denominator)?))
    }
}

#[derive(Clone)]
struct Row {
    edges: Vec<(usize, Interval)>,
    escape: Interval,
    arrival: [Interval; 3],
    total: Interval,
}

/// A retained trajectory can only visit ancestors in the retained graph.
/// Traverse from the extrema first so each pass visits an edge at most once.
fn ancestral_public_rates(rows: &[Row], rates: &[f64]) -> Vec<Interval> {
    let mut order: Vec<_> = (0..rates.len()).collect();
    order.sort_unstable_by(|&a, &b| rates[a].total_cmp(&rates[b]));
    let mut bounds: Vec<_> = rates.iter().copied().map(Interval::point).collect();
    let mut seen = vec![false; rows.len()];
    let mut stack = Vec::new();
    for lower in [true, false] {
        seen.fill(false);
        for &source in &order {
            if std::mem::replace(&mut seen[source], true) {
                continue;
            }
            stack.push(source);
            while let Some(node) = stack.pop() {
                if lower {
                    bounds[node].lower = rates[source];
                } else {
                    bounds[node].upper = rates[source];
                }
                for &(target, rate) in &rows[node].edges {
                    if rate.upper > 0.0 && !std::mem::replace(&mut seen[target], true) {
                        stack.push(target);
                    }
                }
            }
        }
        order.reverse();
    }
    bounds
}

pub(super) fn probability(mut x: Interval) -> Result<Interval> {
    x.lower = x.lower.max(0.0);
    x.upper = x.upper.min(1.0);
    x.validate()?;
    Ok(x)
}

fn exact_field(field: &Affine, coordinates: &[f64], point: &[Interval]) -> Result<Option<f64>> {
    let value = field.at(coordinates)?;
    Ok(
        matches!(field.enclose(point)?, enclosure::FieldEnclosure::Known(i)
        if i == Interval::point(value))
        .then_some(value),
    )
}

fn key(branch: &JointBranch) -> Result<Vec<u8>> {
    owned_key(branch.clone())
}

fn owned_key(mut branch: JointBranch) -> Result<Vec<u8>> {
    branch.mass = 1.0;
    // This diagnostic timestamp does not enter any released event hazard.
    for pending in &mut branch.pending {
        pending.occurred_at = 0.0;
    }
    serde_json::to_vec(&branch).map_err(|error| error.to_string())
}

impl projection::FilteredFspEnclosure {
    /// A match couples the entire mixture component (including Gaussian and
    /// PGF laws). Equal means alone do not give any common probability mass.
    pub(crate) fn posterior_tv_upper(&self, posterior: &JointPosterior) -> Result<f64> {
        self.coupled_posterior_tv_upper(posterior, &self.normalized_partition()?, false)
    }

    /// Incremental wealth ignores historical accrued cash. Retain all
    /// execution and risk resources, including any path-dependent wealth
    /// thresholds, as well as the complete conditional coordinate law.
    pub(super) fn incremental_posterior_tv_upper(
        &self,
        posterior: &JointPosterior,
        partition: &[Interval],
    ) -> Result<f64> {
        self.coupled_posterior_tv_upper(posterior, partition, true)
    }

    fn coupled_posterior_tv_upper(
        &self,
        posterior: &JointPosterior,
        partition: &[Interval],
        incremental: bool,
    ) -> Result<f64> {
        let zero = Interval::point(0.0);
        let total = evolution::represented_mass(&posterior.branches)?;
        let complete_wealth = |branch: &JointBranch| {
            !branch.wealth_is_mean
                && branch.accrued_wealth_bounds == Interval::point(branch.accrued_wealth)
        };
        let component_key = |mut branch: JointBranch| {
            if incremental {
                branch.reset_accrued_wealth();
            }
            owned_key(branch)
        };
        let mut nominal = BTreeMap::new();
        for branch in &posterior.branches {
            if branch.mass == 0.0 || !incremental && !complete_wealth(branch) {
                continue;
            }
            let (w, _) = nominal.entry(component_key(branch.clone())?).or_insert((zero, zero));
            *w = w.add(Interval::point(branch.mass))?;
        }
        for (atom, weight) in self.retained.iter().zip(partition) {
            if weight.lower <= 0.0 {
                continue;
            }
            let branch = atom.clone().into_branch(1.0, 0.0);
            if !incremental && !complete_wealth(&branch) {
                continue;
            }
            let id = component_key(branch)?;
            if let Some((_, matched)) = nominal.get_mut(&id) {
                *matched = matched.add(Interval::point(weight.lower))?;
            }
        }
        // Couple once per complete key, after summing all its disjoint cells.
        let mut common = zero;
        for (w, matched) in nominal.into_values() {
            let lower = matched.lower.min(w.div_positive(total)?.lower).max(0.0);
            common = common.add(Interval::point(lower))?;
        }
        Ok(probability(Interval::point(1.0).sub(common)?)?.upper)
    }
}

impl JointKernel<'_> {
    /// Range of the actual selected immediate jump on paths whose physical
    /// coordinates were not retained. Only the source theta is fixed.
    pub(super) fn packet_jump_on(
        &self,
        flow: &str,
        label: &str,
        payload: &[(usize, f64)],
        modes: impl Iterator<Item = usize>,
    ) -> Option<Interval> {
        let mut domain = enclosure::GlobalPhysicalDomain::new(self.model);
        let mut range: Option<Interval> = None;
        for mode in modes {
            let f = self.model.joint_mode_flow(mode, flow).ok()?;
            if f.scheduled.is_some() {
                return None;
            }
            for mark in f.observations.iter().filter(|m| {
                observed_joint_label(&m.label) == observed_joint_label(label)
                    && matches_reset_payload(m, payload)
                    && !self
                        .law
                        .events_of(mode)
                        .any(|(_, e)| e.flow == flow && e.label == m.label)
            }) {
                for (i, row) in mark.wealth.iter().enumerate() {
                    domain.select(i);
                    for (j, wealth) in row.iter().enumerate() {
                        let rate = &mark.kernel[i][j];
                        if rate.intercept == 0.0
                            && rate.nonlinear.is_empty()
                            && rate.coefficients.iter().all(|&x| x == 0.0)
                        {
                            continue;
                        }
                        let v = domain.range(wealth)?;
                        range = Some(range.map_or(v, |r| Interval {
                            lower: r.lower.min(v.lower),
                            upper: r.upper.max(v.upper),
                        }));
                    }
                }
            }
        }
        range
    }
    pub(crate) fn global_abs_reward_rate(&self, flow: &str) -> Option<Interval> {
        self.abs_reward_rate_on(flow, false, 0..self.model.modes.len())
    }

    /// Predictable rate of absolute wealth variation over a closed set of modes.
    /// A physical event is counted once. Activations and delivery phases have
    /// zero reward. The continuous inventory-price integral is separate.
    pub(super) fn abs_reward_rate_on(
        &self,
        flow: &str,
        unobserved: bool,
        modes: impl Iterator<Item = usize>,
    ) -> Option<Interval> {
        let mut domain = enclosure::GlobalPhysicalDomain::new(self.model);
        let mut bound = 0.0_f64;
        for mode in modes {
            let f = self.model.joint_mode_flow(mode, flow).ok()?;
            if f.scheduled.is_some() {
                return None;
            }
            for i in 0..self.model.hidden_states {
                domain.select(i);
                let abs = |v: Interval| Interval::point(v.lower.abs().max(v.upper.abs()));
                let mut row = abs(domain.range(&f.wealth_rate[i])?);
                let fifo = self.law.fifo.as_ref().filter(|params| params.flow == flow);
                if let Some(params) = fifo {
                    for (channel, side) in [(0, -1), (1, 1)] {
                        // A fill has a nonzero coefficient on the official Mark.
                        // The global physical domain leaves that axis unbounded.
                        if self.law.sweep_slot_bound(mode, side)? > 1
                            && self.law.intensity_scales.get(i).copied().unwrap_or(1.0) > 0.0
                            && domain.rate_cap(&params.rates[channel])?.upper > 0.0
                        {
                            return None;
                        }
                    }
                }
                let mut edge = |rate: &Affine, reward: &Affine| -> Option<()> {
                    let cost = domain.range(reward).map(abs);
                    if cost == Some(Interval::point(0.0)) {
                        return Some(());
                    }
                    let r = domain.rate_cap(rate)?;
                    if r.upper > 0.0 {
                        row = row.add(r.mul(cost?).ok()?).ok()?;
                    }
                    Some(())
                };
                for j in 0..self.model.hidden_states {
                    if j != i {
                        edge(&f.hidden_rates[i][j], &f.hidden_wealth[i][j])?;
                    }
                }
                for mark in f.observations.iter().filter(|mark| {
                    let event = self.law.physical_event(mode, flow, &mark.label);
                    (unobserved || event.is_some())
                        && !(fifo.is_some() && event.is_some_and(|(_, row)| row.sweep.is_some()))
                }) {
                    for j in 0..self.model.hidden_states {
                        edge(&mark.kernel[i][j], &mark.wealth[i][j])?;
                    }
                }
                bound = bound.max(row.upper);
            }
        }
        Some(Interval::point(bound))
    }

    pub(crate) fn global_delivery_slot_birth_rate(&self, flow: &str) -> Option<Interval> {
        self.delivery_slot_birth_rate_on(flow, 0..self.model.modes.len())
    }

    /// Bound the compensator of slot births over a closed set of modes.
    /// Only a physical event can create new fill legs or terminal claims.
    pub(super) fn delivery_slot_birth_rate_on(
        &self,
        flow: &str,
        modes: impl Iterator<Item = usize>,
    ) -> Option<Interval> {
        let mut domain = enclosure::GlobalPhysicalDomain::new(self.model);
        let mut cap = 0.0_f64;
        for mode in modes {
            let f = self.model.joint_mode_flow(mode, flow).ok()?;
            if f.scheduled.is_some() {
                return None;
            }
            for i in 0..self.model.hidden_states {
                domain.select(i);
                let mut row = Interval::point(0.0);
                let fifo = self.law.fifo.as_ref().filter(|p| p.flow == flow);
                if let Some(params) = fifo {
                    let scale = Interval::point(self.law.intensity_scales.get(i).copied().unwrap_or(1.0));
                    for (channel, side) in [(0, -1), (1, 1)] {
                        let slots = self.law.sweep_slot_bound(mode, side)?;
                        row = row.add(domain.rate_cap(&params.rates[channel])?.mul(scale).ok()?
                            .mul(Interval::point(f64::from(slots))).ok()?).ok()?;
                    }
                }
                for (_, e) in self.law.events_of(mode).filter(|(_, e)| e.flow == flow) {
                    if fifo.is_some() && e.sweep.is_some() { continue; }
                    let slots = u32::try_from(e.delivery_slot_births()?).ok()?;
                    if slots == 0 {
                        continue;
                    }
                    let mark = f.observations.iter().find(|m| m.label == e.label)?;
                    for r in &mark.kernel[i] {
                        row = row
                            .add(
                                domain
                                    .rate_cap(r)?
                                    .mul(Interval::point(f64::from(slots)))
                                    .ok()?,
                            )
                            .ok()?;
                    }
                }
                cap = cap.max(row.upper);
            }
        }
        Some(Interval::point(cap))
    }

    pub(super) fn delivery_slot_burst_on(
        &self,
        flow: &str,
        modes: impl Iterator<Item = usize>,
    ) -> Option<usize> {
        let dynamic = self.law.fifo.as_ref().is_some_and(|p| p.flow == flow);
        let mut maximum = 0;
        for mode in modes {
            if dynamic {
                for side in [-1, 1] {
                    maximum = maximum.max(usize::try_from(self.law.sweep_slot_bound(mode, side)?).ok()?);
                }
            }
            for (_, event) in self.law.events_of(mode).filter(|(_, e)| e.flow == flow) {
                if !dynamic || event.sweep.is_none() {
                    maximum = maximum.max(event.delivery_slot_births()?);
                }
            }
        }
        Some(maximum)
    }

    /// Solve the finite killed CME until `duration`, retaining at most
    /// `maximum_states` states. `None` indicates a model outside the proved
    /// stationary domain. `maximum_terms` bounds each Poisson series and the
    /// propagation step budget bounds exact dyadic subdivisions. The support
    /// is chosen by reachability, independent
    /// of branch probability. Initial theta probabilities are interval ratios.
    pub fn conditional_cme_fsp(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: f64,
        maximum_states: usize,
        maximum_terms: usize,
    ) -> Result<Option<ConditionalCmeFsp>> {
        self.conditional_cme_fsp_with_boundary(
            prior,
            flow,
            Interval::point(duration),
            maximum_states,
            maximum_terms,
            None,
            ContinuousLeg::Stationary,
            None,
            false,
            false,
        )
    }

    /// Enclose a genuine first-hit event on the stationary discrete support.
    /// The predicate must depend only on the sufficient physical state and be
    /// invariant under diagnostic timestamps and mean-only historical reward.
    /// Continuous path risk requires a continuous boundary-crossing solver.
    #[allow(clippy::too_many_arguments)]
    pub fn conditional_cme_first_hit(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: f64,
        maximum_states: usize,
        maximum_terms: usize,
        boundary_version: &str,
        boundary: impl Fn(&ConditionalCmeState) -> bool,
    ) -> Result<Option<ConditionalCmeFirstHit>> {
        if boundary_version.trim().is_empty() {
            return Err("missing CME boundary identity".into());
        }
        let predicate = |branch: &JointBranch| {
            boundary(&ConditionalCmeState::from_branch(
                branch.clone(),
                Interval::point(1.0),
            ))
        };
        let mut stopped_events = Vec::new();
        let Some(stopped) = self.conditional_cme_fsp_with_boundary(
            prior,
            flow,
            Interval::point(duration),
            maximum_states,
            maximum_terms,
            Some((&predicate, &mut stopped_events)),
            ContinuousLeg::Stationary,
            None,
            false,
            false,
        )?
        else {
            return Ok(None);
        };
        let hit = stopped_events
            .iter()
            .filter(|cell| cell.cause == ConditionalCmeStopCause::Boundary)
            .try_fold(Interval::point(0.0), |sum, cell| sum.add(cell.probability))?;
        Ok(Some(ConditionalCmeFirstHit {
            kernel_version: stopped.kernel_version,
            boundary_version: boundary_version.into(),
            hit: probability(hit)?,
            states: stopped.states,
            stopped_events,
            escaped: stopped.escaped,
            receipt_before_hit: stopped.first_arrival,
            poisson_tail_upper: stopped.poisson_tail_upper,
        }))
    }

    pub(super) fn conditional_cme_fsp_with_boundary(
        &self,
        prior: &JointPosterior,
        flow: &str,
        horizon: Interval,
        maximum_states: usize,
        maximum_terms: usize,
        mut stopped: Option<(
            &dyn Fn(&JointBranch) -> bool,
            &mut Vec<ConditionalCmeStoppedEvent>,
        )>,
        leg: ContinuousLeg,
        fsp_seed: Option<&projection::FilteredFspEnclosure>,
        unobserved: bool,
        factor_anonymous: bool,
    ) -> Result<Option<ConditionalCmeFsp>> {
        self.law.validate(self.model)?;
        self.model.validate_joint(self.law, prior)?;
        let independent_gaussian = leg != ContinuousLeg::Stationary;
        horizon.validate()?;
        let duration = horizon.upper;
        if factor_anonymous && (stopped.is_some() || !public_rate_range(self.law).is_some_and(|rates| rates.upper > 0.0)) {
            return Err("factored public CME requires a live clock envelope and an endpoint query".into());
        }
        if unobserved && (stopped.is_some() || independent_gaussian) {
            return Err("unobserved CME requires the stationary, non-stopped leg".into());
        }
        if horizon.lower < 0.0 || maximum_states == 0 || maximum_terms == 0 {
            return Err("invalid conditional CME capacity or duration".into());
        }
        if horizon.lower != duration && (stopped.is_some() || leg == ContinuousLeg::ExactAdditive) {
            return Err(
                "exact stopping bins or Gaussian parameters require a point horizon".into(),
            );
        }
        if self.law.path_risk.is_some()
            || !self.model.risk_budgets.is_empty()
            || !self.observation.clock_axes.is_empty()
            || self.mark_wealth.is_some()
        {
            return Ok(None);
        }
        // Before theta expansion, admit the complete product generator. Never
        // normalize or merge nominal Gaussian weights before interval seeding.
        let push_endpoint = |atom: JointBranch| -> Result<Option<JointBranch>> {
            if leg != ContinuousLeg::ExactAdditive {
                return Ok(Some(atom));
            }
            let f = self.model.joint_flow(&atom.state, flow)?;
            Ok(gaussian::exact_additive_endpoint(
                atom,
                f,
                self.model.hidden_states - 1,
                duration,
            ))
        };
        let command_support = CommandSupport::seed(prior, fsp_seed)?
            .map(|support| support.hidden(self, flow, unobserved)).transpose()?;
        let mut states = Vec::<JointBranch>::new();
        let mut initial = Vec::<Interval>::new();
        let mut keys = BTreeMap::<(Vec<u8>, Arc<[UnnotifiedPublic]>), usize>::new();
        let mut public_origins = Vec::<Arc<[UnnotifiedPublic]>>::new();
        let mut public_rates = Vec::new();
        let normalized = fsp_seed.map(|proof| proof.normalized_partition()).transpose()?;
        let mut initial_escape = normalized.as_ref().and_then(|p| p.last()).copied()
            .unwrap_or(Interval::point(0.0));
        // Already-omitted paths and new exits have different initial resources.
        // Carry a moment only when the predecessor bounded it (a marked density
        // alone is insufficient); future births/rewards use the global rates.
        let incoming_moment = |bound: Option<f64>| -> Result<Option<f64>> {
            if initial_escape.upper == 0.0 {
                Ok(Some(0.0))
            } else {
                let proof = fsp_seed.ok_or("missing predecessor for incoming FSP escape")?;
                bound.map(|v| Interval::point(v).div_positive(proof.normalizer).map(|r| r.upper))
                    .transpose()
            }
        };
        let incoming_abs = incoming_moment(fsp_seed.and_then(|p| p.omitted_abs_wealth))?;
        let incoming_slots = incoming_moment(fsp_seed.and_then(|p| p.omitted_delivery_slots))?;
        let mut frontier_abs = Some(0.0_f64);
        let mut frontier_slots = Some(0_usize);
        let mut has_frontier = false;
        let mut projected_fifo = false;
        let mut note_escape = |atom: &JointBranch| {
            has_frontier = true;
            frontier_slots = frontier_slots
                .zip(atom.delivery_slot_ceiling())
                .map(|(a, b)| a.max(b));
            frontier_abs = frontier_abs.and_then(|old| {
                (!atom.wealth_is_mean).then(|| {
                    old.max(atom.accrued_wealth_bounds.lower.abs())
                        .max(atom.accrued_wealth_bounds.upper.abs())
                })
            });
        };
        let mut seed = |atom: JointBranch, weight: Interval| -> Result<()> {
            if weight.upper == 0.0 {
                return Ok(());
            }
            let origin = if factor_anonymous && unobserved { Arc::from(atom.unnotified.as_slice()) } else { Arc::default() };
            let atom_key = (key(&atom)?, Arc::clone(&origin));
            if let Some(&index) = keys.get(&atom_key) {
                initial[index] = initial[index].add(weight)?;
            } else if states.len() < maximum_states {
                keys.insert(atom_key, states.len());
                states.push(atom);
                public_origins.push(origin);
                initial.push(weight);
            } else {
                note_escape(&atom);
                initial_escape = initial_escape.add(weight)?;
            }
            Ok(())
        };
        if let (Some(proof), Some(weights)) = (fsp_seed, &normalized) {
            let mut single = prior.with_branches(Vec::<JointBranch>::new());
            for (cell, &weight) in proof.retained.iter().zip(weights) {
                if weight.upper == 0.0 {
                    continue;
                }
                if (cell.covariance.is_some() && !independent_gaussian)
                    || cell.theta.masses.iter().filter(|&&p| p > 0.0).count() != 1
                    || !cell.theta.masses.contains(&1.0)
                {
                    return Err("invalid stationary receipt seed".into());
                }
                let atom = cell.clone().into_branch(1.0, prior.time);
                single.branches = vec![atom.clone()].into();
                self.model.validate_joint(self.law, &single)?;
                // Includes positive-upper, zero-lower cells absent from prior.
                if independent_gaussian
                    && !evolution::independent_gaussian_generator(self, flow, &single)?
                {
                    return Ok(None);
                }
                let Some(atom) = push_endpoint(atom)? else {
                    return Ok(None);
                };
                seed(atom, weight)?;
            }
        } else {
            if independent_gaussian
                && !evolution::independent_gaussian_generator(self, flow, prior)?
            {
                return Ok(None);
            }
            let mut prior_sum = Interval::point(0.0);
            for branch in &prior.branches {
                if branch.covariance.is_some() && !independent_gaussian {
                    return Ok(None);
                }
                prior_sum = prior_sum.add(Interval::point(branch.mass))?;
            }
            if prior_sum.lower <= 0.0 {
                return Err("zero CME prior mass".into());
            }
            for branch in &prior.branches {
                let mut theta_sum = Interval::point(0.0);
                for &mass in &branch.theta.masses {
                    theta_sum = theta_sum.add(Interval::point(mass))?;
                }
                for (i, &mass) in branch.theta.masses.iter().enumerate() {
                    if mass == 0.0 {
                        continue;
                    }
                    let weight = Interval::point(branch.mass)
                        .div_positive(prior_sum)?
                        .mul(Interval::point(mass).div_positive(theta_sum)?)?;
                    let atom = self.model.joint_point(branch, i, 1.0)?;
                    let Some(atom) = push_endpoint(atom)? else {
                        return Ok(None);
                    };
                    seed(atom, weight)?;
                }
            }
        }
        initial_escape = probability(initial_escape)?;

        let mut absorbing = Vec::new();
        let mut rows = Vec::new();
        let mut index = 0;
        while index < states.len() {
            let source = states[index].clone();
            if stopped
                .as_ref()
                .is_some_and(|(boundary, _)| boundary(&source))
            {
                absorbing.push(index);
                rows.push(Row {
                    edges: Vec::new(),
                    escape: Interval::point(0.0),
                    arrival: [Interval::point(0.0); 3],
                    total: Interval::point(0.0),
                });
                index += 1;
                continue;
            }
            let theta = source
                .theta
                .masses
                .iter()
                .position(|&m| m > 0.0)
                .ok_or("missing CME theta")?;
            let phases = &self.law.delivery.hypotheses[theta];
            if factor_anonymous {
                public_rates.push(phases.public_rates[0]);
            }
            // A live Bernoulli cohort changes under positive-time silence.
            // Its mean is an instantaneous intensity, not a constant killing rate.
            if duration > 0.0
                && phases.public_rates[0] > 0.0
                && !factor_anonymous
                && source.unnotified.iter().any(|u| unobserved || u.presence() != 1.0)
            {
                return Ok(None);
            }
            let spec = self.model.joint_flow(&source.state, flow)?;
            // A quantity-binned Hawkes reset with a nonzero allowed excitation
            // error is not an exact state image, even when its binary reset is exact.
            if self.law.maximum_sweep_jump_error != 0.0
                && (self.law.fifo.as_ref().is_some_and(|p| p.flow == flow)
                    || self.law.events_of(source.state.mode).any(|(_, e)| e.flow == flow && e.sweep.is_some()))
            {
                return Ok(None);
            }
            if spec.scheduled.is_some() || source.covariance.is_some() && !independent_gaussian {
                return Ok(None);
            }
            // A stationary point of a nonlinear field need not have a unique
            // evolution. Only affine drift and structural zero diffusion are
            // admitted until the hybrid continuous solver supplies a proof.
            if !independent_gaussian && spec.drift.iter().any(|field| !field.nonlinear.is_empty()) {
                return Ok(None);
            }
            let point: Vec<_> = source.state.coordinates.iter().copied().map(Interval::point).collect();
            let exact = |field: &Affine| exact_field(field, &source.state.coordinates, &point);
            for field in spec
                .drift
                .iter()
                .chain(&spec.wealth_rate)
                .filter(|_| !independent_gaussian)
            {
                if exact(field)? != Some(0.0) {
                    return Ok(None);
                }
            }
            let zero_field = |field: &Affine| {
                field.intercept == 0.0
                    && field
                        .coefficients
                        .iter()
                        .all(|&coefficient| coefficient == 0.0)
                    && field.nonlinear.is_empty()
            };
            if !independent_gaussian
                && (spec.variance.iter().any(|field| !zero_field(field))
                    || spec.factors.iter().any(|factor| {
                        factor.loadings.iter().any(|&loading| loading != 0.0)
                            && !zero_field(&factor.variance)
                    }))
            {
                return Ok(None);
            }
            for field in spec
                .hidden_rates
                .iter()
                .flatten()
                .chain(spec.hidden_wealth.iter().flatten())
                .chain(
                    spec.observations
                        .iter()
                        .flat_map(|mark| mark.kernel.iter().flatten()),
                )
                .chain(
                    spec.observations
                        .iter()
                        .flat_map(|mark| mark.wealth.iter().flatten()),
                )
            {
                if exact(field)?.is_none() {
                    return Ok(None);
                }
            }
            // Point resets must coincide with their outward interval image.
            for mark in &spec.observations {
                let image = mark.reset.enclose(&point)?;
                let reset = mark.reset.apply(&source.state)?;
                if image
                    .coordinates
                    .iter()
                    .zip(&reset.coordinates)
                    .any(|(a, b)| *a != Interval::point(*b))
                {
                    return Ok(None);
                }
            }
            let mut edges = Vec::new();
            let mut escape = Interval::point(0.0);
            let origin = Arc::clone(&public_origins[index]);
            let mut add_edge = |mut next: JointBranch, rate: Interval| -> Result<()> {
                    next.mass = 1.0;
                    next.pending.retain(pending_notification_unresolved);
                    if rate.upper == 0.0 {
                        return Ok(());
                    }
                    // Do not turn a rounded reward into a point in the joint
                    // state (TV and boundary predicates can distinguish it).
                    if next.accrued_wealth_bounds != Interval::point(next.accrued_wealth)
                        && (next.accrued_wealth_bounds != source.accrued_wealth_bounds
                            || next.accrued_wealth != source.accrued_wealth)
                    {
                        note_escape(&next);
                        escape = escape.add(rate)?;
                        return Ok(());
                    }
                    let next_key = (key(&next)?, Arc::clone(&origin));
                    let target = if let Some(&target) = keys.get(&next_key) {
                        Some(target)
                    } else if states.len() < maximum_states
                        && next.pending.len() <= self.law.maximum_pending
                    {
                        let target = states.len();
                        keys.insert(next_key, target);
                        states.push(next);
                        public_origins.push(Arc::clone(&origin));
                        initial.push(Interval::point(0.0));
                        Some(target)
                    } else {
                        note_escape(&next);
                        None
                    };
                    if let Some(target) = target {
                        edges.push((target, rate));
                    } else {
                        escape = escape.add(rate)?;
                    }
                    Ok(())
            };
            // Pooled sweeps need a two-sided account the FSP enclosure
            // does not carry: every quantity cell stays its own state.
            let (fifo_escape, _) = self.model.joint_hidden_jumps(
                self.law, flow, &source, &source.state.coordinates, None, theta, 1.0, prior.time, false,
                super::PublicSweeps::Hidden,
                |next, _, rate, phase| add_edge(next, Interval::point(rate).mul(Interval::point(phase))?),
            )?;
            let mut arrival = [Interval::point(0.0); 3];
            if !unobserved {
                for item in &source.unnotified {
                    if factor_anonymous && item.presence() != 1.0 {
                        continue;
                    }
                    arrival[0] = arrival[0].add(
                        Interval::point(phases.public_rates[0])
                            .mul(Interval::point(f64::from(item.count)))?
                            .mul(Interval::point(item.presence()))?,
                    )?;
                }
            }
            for (index, pending) in source.pending.iter().enumerate() {
                if !pending.public_received && !pending.public_lost {
                    let rate = Interval::point(phases.public_rates[pending.phase]);
                    if unobserved && rate.upper > 0.0 {
                        let mut next = source.clone();
                        next.pending[index].public_lost = true;
                        add_edge(next, rate)?;
                    } else if !unobserved {
                        arrival[0] = arrival[0].add(rate)?;
                    }
                }
                if unobserved {
                    delivery_evidence::visit_private_loss_rates(self.law, pending, theta, |leg, quantity, completion, rate| {
                        if rate.upper > 0.0 {
                            let mut next = source.clone();
                            apply_private_loss(&mut next.pending[index], leg, quantity, completion)?;
                            add_edge(next, Interval { lower: rate.lower.max(0.0), upper: rate.upper })?;
                        }
                        Ok(())
                    })?;
                } else {
                    arrival[1] = arrival[1].add(private_receipt_rate(self.law, pending, theta)?)?;
                }
            }
            for mark in &spec.observations {
                if self
                    .law
                    .events_of(source.state.mode)
                    .any(|(_, event)| event.flow == flow && event.label == mark.label)
                    || !self
                        .model
                        .joint_mark_enabled(self.law, &source, flow, &mark.label)?
                {
                    continue;
                }
                if unobserved {
                    self.model.immediate_mark_row(self.law, flow, &source, &source.state.coordinates, theta, mark, 1.0, |next, _| {
                        let rate = Interval::point(next.mass);
                        add_edge(next, rate)
                    })?;
                    continue;
                }
                for field in &mark.kernel[theta] {
                    arrival[2] = arrival[2].add(Interval::point(nonnegative_joint(
                        field.at(&source.state.coordinates)?,
                    )?))?;
                }
            }
            escape = escape.add(fifo_escape)?;
            escape.lower = escape.lower.max(0.0);
            projected_fifo |= fifo_escape.upper > 0.0;
            let mut total = escape;
            for &source_rate in &arrival {
                total = total.add(source_rate)?;
            }
            for (_, rate) in &edges {
                total = total.add(*rate)?;
            }
            rows.push(Row {
                edges,
                escape,
                arrival,
                total,
            });
            index += 1;
        }
        if projected_fifo {
            has_frontier = true;
            frontier_abs = None;
            frontier_slots = None;
        }
        let tail_scope = std::cell::OnceCell::new();
        let tail_modes = || {
            tail_scope.get_or_init(|| {
                if let Some(support) = &command_support {
                    self.held_flow_modes_from(
                        std::iter::once(prior.known_mode)
                            .chain(support.possible_modes().iter().copied()),
                        flow,
                    )
                } else {
                    // Omitted paths can have no structural support witness
                    // in an older enclosure. Retain the full-domain bound.
                    Ok((0..self.model.modes.len()).collect())
                }
            })
        };
        let regular = std::cell::OnceCell::new();
        let nonexplosive_tail = || {
            regular.get_or_init(|| {
                let modes = tail_modes().as_ref().map_err(Clone::clone)?;
                // Anchor every positive-upper source cell. An inherited
                // omitted mode gives no witness for its initial memory.
                let complete_seed = fsp_seed
                    .filter(|seed| seed.omitted_weight.upper == 0.0)
                    .map(|seed| {
                        prior.with_branches(
                            seed.retained
                                .iter()
                                .filter(|cell| cell.mass.upper > 0.0)
                                .cloned()
                                .map(|cell| cell.into_branch(1.0, prior.time))
                                .collect::<Vec<_>>(),
                        )
                    });
                let anchor = if fsp_seed.is_none() {
                    Some(prior)
                } else {
                    complete_seed.as_ref()
                };
                if command_support.is_some() {
                    self.nonexplosive_held_flow(anchor, modes, flow)
                } else {
                    self.nonexplosive_from(anchor, modes)
                }
            })
        };
        if (unobserved || factor_anonymous)
            && duration > 0.0
            && (initial_escape.upper > 0.0 || has_frontier)
            && !nonexplosive_tail().as_ref().is_ok_and(|proved| *proved)
        {
            return Ok(None);
        }
        // A truncated numerical frontier cannot bound its own future
        // compensator. Use the complete physical support proved above.
        let slot_tail = |escape: Interval| -> Option<f64> {
            if escape.upper == 0.0 {
                return Some(0.0);
            }
            let slots = u32::try_from(frontier_slots?).ok()?;
            let births = if duration == 0.0 {
                Interval::point(0.0)
            } else {
                self.delivery_slot_birth_rate_on(
                    flow,
                    tail_modes().as_ref().ok()?.iter().copied(),
                )?
                    .mul(Interval::point(duration))
                    .ok()?
            };
            Some(
                Interval::point(f64::from(slots))
                    .add(births)
                    .ok()?
                    .mul(Interval::point(escape.upper))
                    .ok()?
                    .add(Interval::point(incoming_slots?))
                    .ok()?
                    .upper,
            )
        };
        let wealth_tail = |escape: Interval| -> Option<f64> {
            if escape.upper == 0.0 {
                return Some(0.0);
            }
            let future = if duration == 0.0 {
                Interval::point(0.0)
            } else {
                self.abs_reward_rate_on(
                    flow,
                    unobserved,
                    tail_modes().as_ref().ok()?.iter().copied(),
                )?
                    .mul(Interval::point(duration))
                    .ok()?
            };
            Some(
                Interval::point(frontier_abs?)
                    .add(future)
                    .ok()?
                    .mul(Interval::point(escape.upper))
                    .ok()?
                    .add(Interval::point(incoming_abs?))
                    .ok()?
                    .upper,
            )
        };
        let tilted = |escape: Interval| {
            let modes = if duration > 0.0 && escape.upper > 0.0 {
                (*nonexplosive_tail().as_ref().ok()?).then_some(tail_modes().as_ref().ok()?)
            } else {
                None
            };
            slot_moment::propagate(
                self,
                flow,
                duration,
                fsp_seed,
                escape,
                has_frontier.then_some((frontier_slots, frontier_abs)),
                unobserved,
                modes,
            )
        };
        let rate = rows
            .iter()
            .map(|row| row.total.upper)
            .fold(0.0_f64, f64::max);
        let size = states.len();
        let public_rate_ranges = if factor_anonymous {
            ancestral_public_rates(&rows, &public_rates)
        } else {
            Vec::new()
        };
        let mut current = initial;
        current.push(initial_escape);
        current.extend(vec![Interval::point(0.0); size * 3]);
        // Track only actual absorbing coordinates, and only for a stopped-law
        // caller. Ordinary no-message filtering pays no per-slice history cost.
        use ConditionalCmeStopCause::*;
        let mut sinks = Vec::new();
        if stopped.is_some() {
            for &index in &absorbing {
                sinks.push((index, index, Boundary));
            }
            for (index, row) in rows.iter().enumerate() {
                for (j, cause) in [PublicReceipt, PrivateReceipt, OtherReceipt]
                    .into_iter()
                    .enumerate()
                {
                    if row.arrival[j].upper > 0.0 {
                        sinks.push((size + 1 + 3 * index + j, index, cause));
                    }
                }
            }
        }
        let record_horizon =
            |output: &mut Vec<ConditionalCmeStoppedEvent>, masses: &[Interval]| -> Result<()> {
                for (index, &mass) in masses[..size].iter().enumerate() {
                    if mass.upper == 0.0 || absorbing.binary_search(&index).is_ok() {
                        continue;
                    }
                    if output.len() >= self.law.maximum_observations {
                        return Err(qvi::COMPUTE_DEADLINE.into());
                    }
                    output.push(ConditionalCmeStoppedEvent {
                        state_index: index,
                        cause: HorizonWithoutEvent,
                        time_origin_seconds: prior.time,
                        start_offset_seconds: duration,
                        end_offset_seconds: duration,
                        probability: probability(mass)?,
                    });
                }
                Ok(())
            };
        let mut carried = Vec::with_capacity(sinks.len());
        let mut record = |start: f64, end: f64, masses: &[Interval]| -> Result<()> {
            let Some((_, output)) = stopped.as_mut() else {
                return Ok(());
            };
            for &(sink, index, cause) in &sinks {
                let mass = probability(masses[sink])?;
                if mass.upper == 0.0 {
                    continue;
                }
                if output.len() >= self.law.maximum_observations {
                    return Err(qvi::COMPUTE_DEADLINE.into());
                }
                output.push(ConditionalCmeStoppedEvent {
                    state_index: index,
                    cause,
                    time_origin_seconds: prior.time,
                    start_offset_seconds: start,
                    end_offset_seconds: end,
                    probability: mass,
                });
            }
            Ok(())
        };
        record(0.0, 0.0, &current)?;
        if rate == 0.0 || duration == 0.0 {
            if let Some((_, output)) = &mut stopped {
                record_horizon(output, &current)?;
            }
            return Ok(Some(ConditionalCmeFsp {
                kernel_version: qvi::SparseInformationModel::version(self)?,
                command_support: command_support.clone(),
                states: states
                    .into_iter()
                    .zip(current.iter().copied())
                    .map(|(branch, mass)| ConditionalCmeState::from_branch(branch, mass))
                    .collect(),
                escaped: current[size],
                escaped_silent_wealth_abs: wealth_tail(current[size]),
                escaped_delivery_slots_upper: slot_tail(current[size]),
                escaped_slot_moment: tilted(current[size]),
                first_arrival: Interval::point(0.0),
                first_arrival_by_state: vec![Interval::point(0.0); size],
                first_arrival_by_source: vec![
                    ConditionalCmeArrivalMass {
                        public: Interval::point(0.0),
                        private: Interval::point(0.0),
                        other: Interval::point(0.0),
                    };
                    size
                ],
                poisson_tail_upper: 0.0,
                public_origins,
                public_rate_ranges,
            }));
        }
        // Dyadic subdivision preserves the requested binary duration exactly.
        // Reapplying the same semigroup has no time-discretization error and
        // keeps the initial Poisson weight away from exponential underflow.
        let mut step = duration;
        let mut slices = 1_usize;
        while rate * step > 16.0 {
            step *= 0.5;
            slices = slices.checked_mul(2).ok_or(qvi::COMPUTE_DEADLINE)?;
            if slices > self.propagation.maximum_steps || step == 0.0 {
                return Err(qvi::COMPUTE_DEADLINE.into());
            }
        }
        if step * slices as f64 != duration {
            return Err("CME time subdivision loses duration".into());
        }
        // For a rounded canonical clock propagate every t in the enclosure.
        // Reusing an interval at each subdivision can lose dependency, never mass.
        let step_time = if horizon.lower == duration {
            Interval::point(step)
        } else {
            horizon.div_positive(Interval::point(slices as f64))?
        };
        let mut result = current;
        let mut tail = Interval::point(0.0);
        let mut last_time = 0.0;
        let transition = rows.iter().map(|row| {
            qvi::check_decision_deadline()?;
            UniformizedRow::from_rates(row, Interval::point(rate))
        }).collect::<Result<Vec<_>>>()?;
        for slice in 1..=slices {
            // Already absorbed mass stays in its sink with probability one.
            // Propagate only unabsorbed mass into that sink this slice. This
            // measures joint bin flux directly (no cancellation of two CDFs).
            carried.clear();
            for &(sink, _, _) in &sinks {
                carried.push(std::mem::replace(&mut result[sink], Interval::point(0.0)));
            }
            let (next, local_tail) = uniformization_step(
                &transition,
                result,
                rate,
                step_time,
                maximum_terms,
                self.propagation.tolerance,
            )?;
            result = next;
            tail = tail.add(Interval::point(local_tail))?;
            let time = if slice == slices {
                duration
            } else {
                step * slice as f64
            };
            if !sinks.is_empty() && first_arrival::exact_sum(last_time, step) != Some(time) {
                return Err("CME stopping-time bin edge is not exactly representable".into());
            }
            record(last_time, time, &result)?;
            for (&(sink, _, _), &past) in sinks.iter().zip(&carried) {
                result[sink] = probability(past.add(result[sink])?)?;
            }
            last_time = time;
        }
        if let Some((_, output)) = &mut stopped {
            record_horizon(output, &result)?;
        }
        let tail = tail.upper.min(1.0);
        let mut first_arrival_by_source = Vec::with_capacity(size);
        let mut first_arrival_by_state = Vec::with_capacity(size);
        let mut first_arrival = Interval::point(0.0);
        for (row, triple) in rows.iter().zip(result[size + 1..].chunks_exact(3)) {
            let masses: [Interval; 3] = std::array::from_fn(|i| {
                if row.arrival[i].upper == 0.0 {
                    Interval::point(0.0)
                } else {
                    triple[i]
                }
            });
            let state_mass = probability(masses[0].add(masses[1])?.add(masses[2])?)?;
            first_arrival = first_arrival.add(state_mass)?;
            first_arrival_by_state.push(state_mass);
            first_arrival_by_source.push(ConditionalCmeArrivalMass {
                public: masses[0],
                private: masses[1],
                other: masses[2],
            });
        }
        let escaped = if initial_escape.upper == 0.0 && rows.iter().all(|r| r.escape.upper == 0.0) {
            Interval::point(0.0)
        } else {
            result[size]
        };
        let escaped_silent_wealth_abs = wealth_tail(escaped);
        let escaped_delivery_slots_upper = slot_tail(escaped);
        let escaped_slot_moment = tilted(escaped);
        Ok(Some(ConditionalCmeFsp {
            kernel_version: qvi::SparseInformationModel::version(self)?,
            command_support,
            states: states
                .into_iter()
                .zip(result.iter().copied())
                .map(|(branch, mass)| ConditionalCmeState::from_branch(branch, mass))
                .collect(),
            escaped,
            escaped_silent_wealth_abs,
            escaped_delivery_slots_upper,
            escaped_slot_moment,
            first_arrival: probability(first_arrival)?,
            first_arrival_by_state,
            first_arrival_by_source,
            poisson_tail_upper: tail,
            public_origins,
            public_rate_ranges,
        }))
    }
}

struct UniformizedRow {
    stay: Interval,
    edges: Vec<(usize, Interval)>,
    escape: Interval,
    arrival: [Interval; 3],
}

impl UniformizedRow {
    fn from_rates(row: &Row, rate: Interval) -> Result<Self> {
        let stay = probability(Interval::point(1.0).sub(row.total.div_positive(rate)?)?)?;
        let edges = row.edges.iter().map(|&(target, edge)| {
            Ok((target, edge.div_positive(rate)?))
        }).collect::<Result<_>>()?;
        let mut arrival = row.arrival;
        for value in &mut arrival {
            *value = value.div_positive(rate)?;
        }
        Ok(Self { stay, edges, escape: row.escape.div_positive(rate)?, arrival })
    }
}

/// Matrix-free action of one stationary killed semigroup, with independent
/// absorbing coordinates for support escape and each receipt source/state.
fn uniformization_step(
    rows: &[UniformizedRow],
    mut current: Vec<Interval>,
    rate: f64,
    duration: Interval,
    maximum_terms: usize,
    tolerance: f64,
) -> Result<(Vec<Interval>, f64)> {
    let size = rows.len();
    let z = Interval::point(rate).mul(duration)?;
    let (mut poisson, _) = first_arrival::stopped_clock(z, 1.0)?;
    let mut sum_poisson = Interval::point(0.0);
    let mut result = vec![Interval::point(0.0); current.len()];
    for term in 0..maximum_terms {
        qvi::check_decision_deadline()?;
        sum_poisson = sum_poisson.add(poisson)?;
        for (out, mass) in result.iter_mut().zip(&current) {
            *out = out.add(poisson.mul(*mass)?)?;
        }
        let remaining = (1.0 - sum_poisson.lower).next_up().clamp(0.0, 1.0);
        if remaining <= tolerance || term + 1 == maximum_terms {
            break;
        }
        let mut next = vec![Interval::point(0.0); size * 4 + 1];
        next[size..].copy_from_slice(&current[size..]);
        for (i, row) in rows.iter().enumerate() {
            if current[i].upper == 0.0 {
                continue;
            }
            next[i] = next[i].add(current[i].mul(row.stay)?)?;
            for &(target, edge) in &row.edges {
                next[target] =
                    next[target].add(current[i].mul(edge)?)?;
            }
            next[size] =
                next[size].add(current[i].mul(row.escape)?)?;
            for (source, &source_probability) in row.arrival.iter().enumerate() {
                let target = size + 1 + i * 3 + source;
                next[target] = next[target]
                    .add(current[i].mul(source_probability)?)?;
            }
        }
        for value in &mut next {
            *value = probability(*value)?;
        }
        current = next;
        poisson = poisson
            .mul(z)?
            .div_positive(Interval::point((term + 1) as f64))?;
    }
    let tail = (1.0 - sum_poisson.lower).next_up().clamp(0.0, 1.0);
    for value in &mut result {
        *value = probability(value.add(Interval {
            lower: 0.0,
            upper: tail,
        })?)?;
    }
    Ok((result, tail))
}
