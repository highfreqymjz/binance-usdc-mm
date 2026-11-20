//! Finite-state projection of the stationary, no-receipt part of the joint kernel.
//!
//! The returned mass is unnormalized. A separate absorbing state records the
//! first exit from the chosen support and another records the first receipt.
//! Continuous motion and rate/reset arithmetic that cannot be enclosed are
//! outside this operator's domain.
use super::*;
use qvi::cell_enclosure::Interval;
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ContinuousLeg {
    Stationary,
    RoundedEndpoint,
    ExactAdditive,
}

/// The notification state used by the Markov generator. Physical occurrence
/// times are deliberately excluded because the projection integrates them out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionalCmeNotification {
    pub event: usize,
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
    fn into_branch(self, mass: f64, diagnostic_time: f64) -> JointBranch {
        JointBranch {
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

    fn from_branch(branch: JointBranch, mass: Interval) -> Self {
        Self {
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
    /// First-arrival mass indexed by the pre-receipt state in `states`.
    pub first_arrival_by_state: Vec<Interval>,
    pub first_arrival_by_source: Vec<ConditionalCmeArrivalMass>,
    pub poisson_tail_upper: f64,
}

impl ConditionalCmeFsp {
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
        let (label, private) = match observation {
            JointObservation::Public { label, .. } | JointObservation::Other { label, .. } => {
                (label.as_str(), None)
            }
            JointObservation::Private {
                legs, completions, ..
            } => {
                let (fresh, done) = private_innovation(kernel.law, prior, legs, completions)?;
                let fill = fresh.first().copied();
                let completion = done.first().copied();
                let name = match (fill, completion) {
                    (Some(_), Some(_)) => "private:fill+completion",
                    (Some(_), None) => "private:fill",
                    (None, Some(_)) => "private:completion",
                    (None, None) => return Err("private packet has no fresh evidence".into()),
                };
                (name, Some((fill, completion)))
            }
            _ => return Err("not an immediate mark or identified private fill".into()),
        };
        let zero = Interval::point(0.0);
        let mut retained = zero;
        let mut selected = zero;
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
            } else {
                if atoms.len() >= kernel.law.maximum_branches {
                    return Err("marked posterior sufficient-state capacity exceeded".into());
                }
                atoms.insert(id, ConditionalCmeState::from_branch(next, density));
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
            if let JointObservation::Public { trade, .. } = observation {
                // The stationary row builder admits only deterministic PGF cohorts.
                // Thus this decrement and its u32 multiplicity are exact, not a
                // certificate for a floating-point derivative root projection.
                if b.unnotified.iter().any(|g| g.presence() != 1.0)
                    || b.public_receipt_groups().any(|(_, g)| g.len() != 1)
                {
                    return Err("public receipt requires exact count multiplicity".into());
                }
                let i = b
                    .theta
                    .masses
                    .iter()
                    .position(|&p| p == 1.0)
                    .ok_or("missing source theta")?;
                Model::public_destinations(
                    kernel.law,
                    &b,
                    label,
                    trade,
                    |sweep| {
                        let p = sweep.likelihood_enclosure(kernel.law, trade)?;
                        Ok((p.upper > 0.0).then_some(p))
                    },
                    |next, phase, count, p| {
                        let m = state
                            .mass
                            .mul(Interval::point(
                                kernel.law.delivery.hypotheses[i].public_rates[phase],
                            ))?
                            .mul(Interval::point(count))?
                            .mul(p)?;
                        record(next, m)
                    },
                )?;
                continue;
            }
            if let Some((leg, completion)) = private {
                let i = b
                    .theta
                    .masses
                    .iter()
                    .position(|&w| w == 1.0)
                    .ok_or("missing source theta")?;
                let destination = |owner, fill| -> Result<JointBranch> {
                    let mut next = b.clone();
                    apply_private_receipt(
                        kernel.law,
                        &mut next,
                        owner,
                        fill,
                        completion.is_some(),
                    )?;
                    Ok(next)
                };
                let Some(leg) = leg else {
                    let received = completion.ok_or("standalone terminal receipt missing")?;
                    for (k, pending) in b.pending.iter().enumerate() {
                        if !completion_matches(pending, kernel.law, received) {
                            continue;
                        }
                        let Some(contract) = eligible_completion(kernel.law, pending, None)? else {
                            continue;
                        };
                        let m = state
                            .mass
                            .mul(Interval::point(contract.rates_per_second[i][pending.phase]))?;
                        if m.upper > 0.0 {
                            record(destination(k, None)?, m)?;
                        }
                    }
                    continue;
                };
                Model::visit_fill_owners(kernel.law, &b, leg, completion, |k, l, pending| {
                    let remaining = remaining_fill_atoms(&pending.fills[l])?;
                    let mut compatible = zero;
                    let mut selected_size = zero;
                    for (q, weight) in private_sizes(&kernel.law.delivery, remaining) {
                        compatible = compatible.add(Interval::point(weight))?;
                        if q == leg.quantity_atoms {
                            selected_size = selected_size.add(Interval::point(weight))?;
                        }
                    }
                    if selected_size.upper == 0.0 {
                        return Ok(());
                    }
                    let size = probability(selected_size.div_positive(compatible)?)?;
                    let terminal =
                        eligible_completion(kernel.law, pending, Some((l, leg.quantity_atoms)))?;
                    let bundled = Interval::point(
                        terminal.map_or(0.0, |c| c.fill_probability[i][pending.phase]),
                    );
                    let mark = if completion.is_some() {
                        bundled
                    } else {
                        probability(Interval::point(1.0).sub(bundled)?)?
                    };
                    let m = state
                        .mass
                        .mul(Interval::point(
                            kernel.law.delivery.hypotheses[i].private_rates[pending.phase],
                        ))?
                        .mul(size)?
                        .mul(mark)?;
                    if m.upper > 0.0 {
                        record(destination(k, Some((l, leg)))?, m)?;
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
                |_, next| {
                    let m = state.mass.mul(Interval::point(next.mass))?;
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
        let omitted = if escaped.upper == 0.0 {
            zero
        } else if matches!(observation, JointObservation::Public { .. }) {
            let slots = self
                .escaped_delivery_slots_upper
                .ok_or("missing public delivery-slot bound after escape")?;
            let cap = kernel
                .law
                .delivery
                .hypotheses
                .iter()
                .flat_map(|h| h.public_rates.iter().copied())
                .fold(0.0, f64::max);
            Interval {
                lower: 0.0,
                upper: slots,
            }
            .mul(Interval::point(cap))?
        } else if let Some((fill, _)) = private {
            let slots = self
                .escaped_delivery_slots_upper
                .ok_or("missing global private slot birth bound after escape")?;
            let cap = if fill.is_some() {
                kernel
                    .law
                    .delivery
                    .hypotheses
                    .iter()
                    .flat_map(|h| h.private_rates.iter().copied())
                    .fold(0.0, f64::max)
            } else {
                kernel
                    .law
                    .events
                    .iter()
                    .filter_map(|e| e.completion.as_ref())
                    .flat_map(|c| c.rates_per_second.iter().flatten().copied())
                    .fold(0.0, f64::max)
            };
            Interval {
                lower: 0.0,
                upper: slots,
            }
            .mul(Interval::point(cap))?
        } else {
            let projection = JointSupportProjection {
                upper_odds: None,
                public_count_ceiling: None,
            };
            let cap = projection
                .observation_upper(kernel.model, kernel.law, flow, observation)?
                .ok_or("unbounded marked density after CME escape")?;
            // An immediate command mark transports orders but creates no
            // pending delivery slots. Its predictable likelihood is <= cap on
            // every omitted path. Bound the absolute jump on that same mark.
            let cap = Interval::point(cap);
            delivery_slots = self
                .escaped_delivery_slots_upper
                .and_then(|n| cap.mul(Interval::point(n)).ok())
                .map(|v| v.upper);
            let jump = kernel
                .model
                .modes
                .iter()
                .flat_map(|m| &m.flows)
                .filter(|f| f.id == flow)
                .flat_map(|f| &f.observations)
                .filter(|m| observed_joint_label(&m.label) == observed_joint_label(label))
                .flat_map(|m| m.wealth.iter().flatten())
                .try_fold(0.0_f64, |v, field| {
                    (field.nonlinear.is_empty() && field.coefficients.iter().all(|&c| c == 0.0))
                        .then(|| v.max(field.intercept.abs()))
                });
            abs_wealth = self
                .escaped_silent_wealth_abs
                .zip(jump)
                .and_then(|(w, jump)| {
                    let before_and_jump = Interval::point(w)
                        .add(escaped.mul(Interval::point(jump)).ok()?)
                        .ok()?;
                    Some(cap.mul(before_and_jump).ok()?.upper)
                });
            escaped.mul(cap)?
        };
        let density = selected.add(omitted)?;
        if density.lower <= 0.0 || retained.lower <= 0.0 {
            return Err("no positive lower bound on marked CME evidence".into());
        }
        let proof = projection::FilteredFspEnclosure {
            evidence: projection::FspEvidence::Mark {
                label: label.to_owned(),
                conditional_intensity: density
                    .div_positive(probability(retained.add(escaped)?)?)?,
            },
            continuation_anchor: None,
            normalizer: density,
            omitted_delivery_slots: if omitted.upper == 0.0 {
                Some(0.0)
            } else {
                delivery_slots
            },
            omitted_abs_wealth: if omitted.upper == 0.0 {
                Some(0.0)
            } else {
                abs_wealth
            },
            retained: atoms.into_values().collect(),
            omitted_weight: Interval {
                lower: 0.0,
                upper: omitted.upper,
            },
        };
        proof.validate()?;
        Ok(proof)
    }

    /// Convert the enclosed killed law into the production filtering measure.
    /// Lower masses provide a positive numerical posterior. Its total-variation
    /// distance from the exact conditional law includes interval widths,
    /// Poisson truncation and every path escaping the reachable support.
    pub(super) fn into_silent_transition(
        self,
        prior: &JointPosterior,
        end: f64,
        retain_silence: bool,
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
        let evidence = probability(survival.add(omitted)?)?;
        let mut branches = Vec::new();
        for state in &self.states {
            if state.mass.lower > 0.0 {
                branches.push(state.clone().into_branch(state.mass.lower, prior.time));
            }
        }
        let mut posterior = prior.with_branches(branches);
        posterior.time = end;
        let represented = normalize_joint(&mut posterior)?;
        let log_likelihood = represented.min(1.0).ln();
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
                })
            })
            .transpose()?;
        let expected_wealth = joint_wealth(&posterior);
        let expected_wealth_error = self
            .conditional_accrued_wealth()?
            .map(|range| {
                range
                    .sub(Interval::point(expected_wealth))
                    .map(|d| d.lower.abs().max(d.upper.abs()))
            })
            .transpose()?;
        let first_arrival = Some(
            self.arrival_probability_bound()?
                .sub(Interval::point(self.first_arrival.lower))?
                .upper
                .min(1.0),
        );
        let filtered_fsp = if retain_silence {
            let proof = projection::FilteredFspEnclosure {
                evidence: projection::FspEvidence::Silence,
                continuation_anchor: None,
                normalizer: evidence,
                retained: self.states,
                omitted_weight: omitted,
                omitted_abs_wealth: self.escaped_silent_wealth_abs,
                omitted_delivery_slots: self.escaped_delivery_slots_upper,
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
                observation_likelihood: Some(likelihood_error),
                filtered_fsp,
                transition: Some(transition_error),
                escaped_tail: Some(escaped_posterior.upper),
                path_risk: None,
                first_arrival,
                continuous_spatial: Some(0.0),
                time_discretization: Some(0.0),
                operator_splitting: Some(0.0),
                boundary_crossing: None,
                nonpositive_mark_before_receipt: None,
                nonpositive_mark_given_silence: None,
                nonpositive_mark_at_receipt: None,
                inventory_limit_before_receipt: None,
                account_limit_before_receipt: None,
                expected_wealth_error,
                wealth_tail: self.escaped_silent_wealth_abs.and_then(|v| {
                    Interval::point(v)
                        .div_positive(evidence)
                        .ok()?
                        .mul(Interval::point(2.0))
                        .ok()
                        .map(|i| i.upper)
                }),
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
        let Some(tail) = self.escaped_silent_wealth_abs else {
            return Ok(None);
        };
        let mut value = Interval {
            lower: -tail,
            upper: tail,
        };
        let mut survival = Interval::point(0.0);
        for state in &self.states {
            survival = survival.add(state.mass)?;
            value = value.add(state.mass.mul(state.accrued_wealth_bounds)?)?;
        }
        if survival.lower <= 0.0 {
            return Ok(None);
        }
        Ok(Some(value.div_positive(probability(survival.add(
            Interval {
                lower: 0.0,
                upper: self.escaped.upper,
            },
        )?)?)?))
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

fn probability(mut x: Interval) -> Result<Interval> {
    x.lower = x.lower.max(0.0);
    x.upper = x.upper.min(1.0);
    x.validate()?;
    Ok(x)
}

fn exact_field(field: &Affine, coordinates: &[f64]) -> Result<Option<f64>> {
    let point: Vec<_> = coordinates.iter().copied().map(Interval::point).collect();
    let value = field.at(coordinates)?;
    Ok(
        matches!(field.enclose(&point)?, enclosure::FieldEnclosure::Known(i)
        if i == Interval::point(value))
        .then_some(value),
    )
}

fn key(branch: &JointBranch) -> Result<Vec<u8>> {
    let mut branch = branch.clone();
    branch.mass = 1.0;
    // This diagnostic timestamp does not enter any released event hazard.
    for pending in &mut branch.pending {
        pending.occurred_at = 0.0;
    }
    serde_json::to_vec(&branch).map_err(|error| error.to_string())
}

impl JointKernel<'_> {
    /// Global predictable rate of absolute wealth increments on a silent leg.
    /// A physical event is counted once before its delivery phases; activation
    /// and phase transitions have zero reward. Ignoring guards only increases
    /// this bound. Coordinate-dependent coefficients lack a global bound here.
    fn global_abs_reward_rate(&self, flow: &str) -> Option<Interval> {
        fn constant(f: &Affine) -> Option<f64> {
            (f.intercept.is_finite()
                && f.nonlinear.is_empty()
                && f.coefficients.iter().all(|&c| c == 0.0))
            .then_some(f.intercept)
        }
        let mut bound = 0.0_f64;
        for (mode, spec) in self.model.modes.iter().enumerate() {
            let f = spec.flows.iter().find(|f| f.id == flow)?;
            if f.scheduled.is_some() {
                return None;
            }
            for i in 0..self.model.hidden_states {
                let mut row = Interval::point(constant(&f.wealth_rate[i])?.abs());
                let mut edge = |rate: &Affine, reward: &Affine| -> Option<()> {
                    let rate = constant(rate)?;
                    if rate < 0.0 {
                        return None;
                    }
                    if rate > 0.0 {
                        row = row
                            .add(
                                Interval::point(rate)
                                    .mul(Interval::point(constant(reward)?.abs()))
                                    .ok()?,
                            )
                            .ok()?;
                    }
                    Some(())
                };
                for j in 0..self.model.hidden_states {
                    if j != i {
                        edge(&f.hidden_rates[i][j], &f.hidden_wealth[i][j])?;
                    }
                }
                for (_, event) in self.law.events_of(mode).filter(|(_, e)| e.flow == flow) {
                    let mark = f.observations.iter().find(|m| m.label == event.label)?;
                    for j in 0..self.model.hidden_states {
                        edge(&mark.kernel[i][j], &mark.wealth[i][j])?;
                    }
                }
                bound = bound.max(row.upper);
            }
        }
        Some(Interval::point(bound))
    }

    /// Bound the compensator of slot births even outside the enumerated graph.
    /// Ignore enabling guards; phase changes, activation and notification
    /// delivery cannot create new physical fill legs or terminal claims.
    fn global_delivery_slot_birth_rate(&self, flow: &str) -> Option<Interval> {
        let mut cap = 0.0_f64;
        for (mode, model) in self.model.modes.iter().enumerate() {
            let f = model.flows.iter().find(|f| f.id == flow)?;
            if f.scheduled.is_some() {
                return None;
            }
            for i in 0..self.model.hidden_states {
                let mut row = Interval::point(0.0);
                for (_, e) in self.law.events_of(mode).filter(|(_, e)| e.flow == flow) {
                    let slots = u32::try_from(
                        e.fill_legs
                            .len()
                            .checked_add(usize::from(e.completion.is_some()))?
                            .checked_add(usize::from(e.public_label.is_some()))?,
                    )
                    .ok()?;
                    if slots == 0 {
                        continue;
                    }
                    let mark = f.observations.iter().find(|m| m.label == e.label)?;
                    for r in &mark.kernel[i] {
                        if !r.nonlinear.is_empty()
                            || r.coefficients.iter().any(|&c| c != 0.0)
                            || r.intercept < 0.0
                        {
                            return None;
                        }
                        row = row
                            .add(
                                Interval::point(r.intercept)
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

    /// Transport a certified incoming posterior through the same killed kernel.
    /// A coupling can disagree on at most `delta` mass. Its common submeasure
    /// evolves on the nominal rows. Each retained outcome can lose up to delta
    /// absolute mass, including outcomes entirely inside the chosen support.
    /// The unmatched true paths enter the unresolved (escape) account at t=0.
    /// Value callers must bound their payoff on these paths as well.
    pub fn conditional_cme_fsp_from_transition(
        &self,
        prior: &JointTransition,
        flow: &str,
        duration: f64,
        maximum_states: usize,
        maximum_terms: usize,
    ) -> Result<Option<ConditionalCmeFsp>> {
        let error = &prior.operator_error;
        error.validate()?;
        if !error.certified {
            return Ok(None);
        }
        let version = qvi::SparseInformationModel::version(self)?;
        if error.kernel_version.as_deref() != Some(version.as_str()) {
            return Err("CME incoming error belongs to another joint kernel".into());
        }
        let projected = match prior.support_projection {
            Some(projection) => {
                projection.validate()?;
                projection.probability_upper()?
            }
            None => 0.0,
        };
        let tail = error
            .escaped_tail
            .ok_or("missing CME incoming tail bound")?;
        let tv = error
            .transition
            .ok_or("missing CME incoming posterior TV bound")?;
        // Conservative even for producers reporting retained-law TV separately
        // from escape. Overlap between these allowances only widens the bound.
        let delta = Interval::point(tv)
            .add(Interval::point(tail.max(projected)))?
            .upper
            .min(1.0);
        let Some(mut result) = self.conditional_cme_fsp(
            &prior.posterior,
            flow,
            duration,
            maximum_states,
            maximum_terms,
        )?
        else {
            return Ok(None);
        };
        if delta > 0.0 {
            result.escaped_delivery_slots_upper = None;
            result.escaped_silent_wealth_abs = None; // Unmatched prior paths have no reward envelope.
            let allowance = Interval::point(delta);
            let common = |mass: Interval| -> Result<Interval> {
                Ok(Interval {
                    lower: mass.sub(allowance)?.lower.max(0.0),
                    upper: mass.upper,
                })
            };
            for state in &mut result.states {
                state.mass = common(state.mass)?;
            }
            result.first_arrival = common(result.first_arrival)?;
            for mass in &mut result.first_arrival_by_state {
                *mass = common(*mass)?;
            }
            for mass in &mut result.first_arrival_by_source {
                mass.public = common(mass.public)?;
                mass.private = common(mass.private)?;
                mass.other = common(mass.other)?;
            }
            // Nominal escaped paths can lose mass to the unmatched component.
            // Its actual size can be anywhere from zero through delta.
            result.escaped = probability(common(result.escaped)?.add(Interval {
                lower: 0.0,
                upper: delta,
            })?)?;
        }
        Ok(Some(result))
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
            duration,
            maximum_states,
            maximum_terms,
            None,
            ContinuousLeg::Stationary,
            None,
        )
    }

    pub(super) fn conditional_cme_fsp_independent_gaussian(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: f64,
        maximum_states: usize,
        maximum_terms: usize,
    ) -> Result<Option<ConditionalCmeFsp>> {
        if !super::evolution::independent_gaussian_generator(self, flow, prior)? {
            return Ok(None);
        }
        self.conditional_cme_fsp_with_boundary(
            prior,
            flow,
            duration,
            maximum_states,
            maximum_terms,
            None,
            ContinuousLeg::RoundedEndpoint,
            None,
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
            duration,
            maximum_states,
            maximum_terms,
            Some((&predicate, &mut stopped_events)),
            ContinuousLeg::Stationary,
            None,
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
        duration: f64,
        maximum_states: usize,
        maximum_terms: usize,
        mut stopped: Option<(
            &dyn Fn(&JointBranch) -> bool,
            &mut Vec<ConditionalCmeStoppedEvent>,
        )>,
        leg: ContinuousLeg,
        fsp_seed: Option<&projection::FilteredFspEnclosure>,
    ) -> Result<Option<ConditionalCmeFsp>> {
        self.law.validate(self.model)?;
        self.model.validate_joint(self.law, prior)?;
        let independent_gaussian = leg != ContinuousLeg::Stationary;
        if !duration.is_finite() || duration < 0.0 || maximum_states == 0 || maximum_terms == 0 {
            return Err("invalid conditional CME capacity or duration".into());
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
        let mut states = Vec::<JointBranch>::new();
        let mut initial = Vec::<Interval>::new();
        let mut keys = BTreeMap::<Vec<u8>, usize>::new();
        let mut initial_escape = if let Some(proof) = fsp_seed {
            proof.validate()?;
            probability(proof.omitted_weight.div_positive(proof.normalizer)?)?
        } else {
            Interval::point(0.0)
        };
        // Already-omitted paths and new exits have different initial resources.
        // Carry a moment only when the predecessor bounded it (a marked density
        // alone is insufficient); future births/rewards use the global rates.
        let incoming_moment = |bound: Option<f64>| -> Option<f64> {
            if initial_escape.upper == 0.0 {
                Some(0.0)
            } else {
                Some(
                    Interval::point(bound?)
                        .div_positive(fsp_seed?.normalizer)
                        .ok()?
                        .upper,
                )
            }
        };
        let incoming_abs = incoming_moment(fsp_seed.and_then(|p| p.omitted_abs_wealth));
        let incoming_slots = incoming_moment(fsp_seed.and_then(|p| p.omitted_delivery_slots));
        let mut frontier_abs = Some(0.0_f64);
        let mut frontier_slots = Some(0_usize);
        let mut note_escape = |atom: &JointBranch| {
            let anonymous = atom.unnotified.iter().try_fold(0_usize, |n, g| {
                n.checked_add(usize::try_from(g.count).ok()?)
            });
            let slots = anonymous.and_then(|n| {
                atom.pending.iter().try_fold(n, |sum, p| {
                    sum.checked_add(p.fills.len())?
                        .checked_add(usize::from(p.completion.is_some()))?
                        .checked_add(usize::from(!p.public_received && !p.public_lost))
                })
            });
            frontier_slots = frontier_slots.zip(slots).map(|(a, b)| a.max(b));
            frontier_abs = frontier_abs.and_then(|old| {
                (!atom.wealth_is_mean).then(|| {
                    old.max(atom.accrued_wealth_bounds.lower.abs())
                        .max(atom.accrued_wealth_bounds.upper.abs())
                })
            });
        };
        let mut seed = |atom: JointBranch, weight: Interval| -> Result<()> {
            let atom_key = key(&atom)?;
            if let Some(&index) = keys.get(&atom_key) {
                initial[index] = initial[index].add(weight)?;
            } else if states.len() < maximum_states {
                keys.insert(atom_key, states.len());
                states.push(atom);
                initial.push(weight);
            } else {
                note_escape(&atom);
                initial_escape = initial_escape.add(weight)?;
            }
            Ok(())
        };
        if let Some(proof) = fsp_seed {
            let mut single = prior.with_branches(Vec::<JointBranch>::new());
            for cell in &proof.retained {
                if cell.mass.upper == 0.0 {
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
                seed(
                    atom,
                    probability(cell.mass.div_positive(proof.normalizer)?)?,
                )?;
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
            if source.unnotified.iter().any(|u| u.presence() != 1.0) {
                return Ok(None);
            }
            let theta = source
                .theta
                .masses
                .iter()
                .position(|&m| m > 0.0)
                .ok_or("missing CME theta")?;
            let spec = self.model.joint_flow(&source.state, flow)?;
            // A quantity-binned Hawkes reset with a nonzero allowed excitation
            // error is not an exact state image, even when its binary reset is exact.
            if self.law.maximum_sweep_jump_error != 0.0
                && self
                    .law
                    .events_of(source.state.mode)
                    .any(|(_, e)| e.flow == flow && e.sweep.is_some())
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
            for field in spec
                .drift
                .iter()
                .chain(&spec.wealth_rate)
                .filter(|_| !independent_gaussian)
            {
                if exact_field(field, &source.state.coordinates)? != Some(0.0) {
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
                if exact_field(field, &source.state.coordinates)?.is_none() {
                    return Ok(None);
                }
            }
            // Point resets must coincide with their outward interval image.
            let point: Vec<_> = source
                .state
                .coordinates
                .iter()
                .copied()
                .map(Interval::point)
                .collect();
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
            self.model.joint_hidden_jumps(
                self.law,
                flow,
                &source,
                &source,
                theta,
                1.0,
                prior.time,
                |mut next, _, rate, phase| {
                    next.mass = 1.0;
                    next.pending.retain(pending_notification_unresolved);
                    let rate = Interval::point(rate).mul(Interval::point(phase))?;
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
                    let next_key = key(&next)?;
                    let target = if let Some(&target) = keys.get(&next_key) {
                        Some(target)
                    } else if states.len() < maximum_states
                        && next.pending.len() <= self.law.maximum_pending
                    {
                        let target = states.len();
                        keys.insert(next_key, target);
                        states.push(next);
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
                },
            )?;
            let mut arrival = [Interval::point(0.0); 3];
            let phases = &self.law.delivery.hypotheses[theta];
            for item in &source.unnotified {
                arrival[0] = arrival[0].add(
                    Interval::point(phases.public_rates[0])
                        .mul(Interval::point(f64::from(item.count)))?,
                )?;
            }
            for pending in &source.pending {
                if !pending.public_received && !pending.public_lost {
                    arrival[0] =
                        arrival[0].add(Interval::point(phases.public_rates[pending.phase]))?;
                }
                arrival[1] = arrival[1].add(private_receipt_rate(self.law, pending, theta)?)?;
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
                for field in &mark.kernel[theta] {
                    arrival[2] = arrival[2].add(Interval::point(nonnegative_joint(
                        field.at(&source.state.coordinates)?,
                    )?))?;
                }
            }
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
        // After first exit the retained rows no longer describe the process.
        // Bound future absolute reward by the compensator on the *whole* model,
        // not by the largest rate among the enumerated rows.
        let slot_tail = |escape: Interval| -> Option<f64> {
            if escape.upper == 0.0 {
                return Some(0.0);
            }
            let slots = u32::try_from(frontier_slots?).ok()?;
            let births = if duration == 0.0 {
                Interval::point(0.0)
            } else {
                self.global_delivery_slot_birth_rate(flow)?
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
                self.global_abs_reward_rate(flow)?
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
        let rate = rows
            .iter()
            .map(|row| row.total.upper)
            .fold(0.0_f64, f64::max);
        let size = states.len();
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
                states: states
                    .into_iter()
                    .zip(current.iter().copied())
                    .map(|(branch, mass)| ConditionalCmeState::from_branch(branch, mass))
                    .collect(),
                escaped: current[size],
                escaped_silent_wealth_abs: wealth_tail(current[size]),
                escaped_delivery_slots_upper: slot_tail(current[size]),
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
        let mut result = current;
        let mut tail = Interval::point(0.0);
        let mut last_time = 0.0;
        for slice in 1..=slices {
            // Already absorbed mass stays in its sink with probability one.
            // Propagate only unabsorbed mass into that sink this slice. This
            // measures joint bin flux directly (no cancellation of two CDFs).
            carried.clear();
            for &(sink, _, _) in &sinks {
                carried.push(std::mem::replace(&mut result[sink], Interval::point(0.0)));
            }
            let (next, local_tail) = uniformization_step(
                &rows,
                result,
                rate,
                step,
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
        Ok(Some(ConditionalCmeFsp {
            kernel_version: qvi::SparseInformationModel::version(self)?,
            states: states
                .into_iter()
                .zip(result.iter().copied())
                .map(|(branch, mass)| ConditionalCmeState::from_branch(branch, mass))
                .collect(),
            escaped,
            escaped_silent_wealth_abs: wealth_tail(escaped),
            escaped_delivery_slots_upper: slot_tail(escaped),
            first_arrival: probability(first_arrival)?,
            first_arrival_by_state,
            first_arrival_by_source,
            poisson_tail_upper: tail,
        }))
    }
}

/// Matrix-free action of one stationary killed semigroup, with independent
/// absorbing coordinates for support escape and each receipt source/state.
fn uniformization_step(
    rows: &[Row],
    mut current: Vec<Interval>,
    rate: f64,
    duration: f64,
    maximum_terms: usize,
    tolerance: f64,
) -> Result<(Vec<Interval>, f64)> {
    let size = rows.len();
    let z = Interval::point(rate).mul(Interval::point(duration))?;
    let (mut poisson, _) = first_arrival::stopped_clock(Interval::point(rate), duration)?;
    let mut sum_poisson = Interval::point(0.0);
    let mut result = vec![Interval::point(0.0); current.len()];
    for term in 0..maximum_terms {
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
            let stay = probability(
                Interval::point(1.0).sub(row.total.div_positive(Interval::point(rate))?)?,
            )?;
            next[i] = next[i].add(current[i].mul(stay)?)?;
            for &(target, edge) in &row.edges {
                next[target] =
                    next[target].add(current[i].mul(edge.div_positive(Interval::point(rate))?)?)?;
            }
            next[size] =
                next[size].add(current[i].mul(row.escape.div_positive(Interval::point(rate))?)?)?;
            for (source, &source_rate) in row.arrival.iter().enumerate() {
                let target = size + 1 + i * 3 + source;
                next[target] = next[target]
                    .add(current[i].mul(source_rate.div_positive(Interval::point(rate))?)?)?;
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
