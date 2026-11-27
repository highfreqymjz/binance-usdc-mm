//! Positive hybrid evolution of the existing generator.
//!
//! This is a finite cubature approximation, not a continuous transition
//! density. In particular, its atomic endpoint law cannot justify a density
//! likelihood for arbitrary real market samples. The unproved spatial,
//! splitting, boundary, tail and upstream roundoff errors remain Unknown
//! in the structured operator error. A capacity failure propagates as an error,
//! not as a renormalized subset of the available finite support.
//! It nevertheless evolves continuous coordinates *between* point steps, so
//! later physical/notification rates see the evolved prices, ages and memory.
use super::projection::{ProjectionMode, PropagationRoute};
use super::*;
use crate::joint::qvi::cell_enclosure::Interval;

/// Encloses the exact sum of the *stored binary64* atom masses, before
/// normalization. The bounded accumulator books its own merge deficits.
/// Products before insertion and paths outside the grid have separate errors.
pub(super) fn represented_mass<'a>(
    branches: impl IntoIterator<Item = &'a JointBranch>,
) -> Result<Interval> {
    let mut total = Interval::point(0.0);
    for branch in branches {
        if !branch.mass.is_finite() || branch.mass < 0.0 {
            return Err("invalid unnormalized hybrid atom mass".into());
        }
        total = total.add(Interval::point(branch.mass))?;
    }
    Ok(total)
}

fn constant_fields<'a>(fields: impl IntoIterator<Item = &'a Affine>) -> bool {
    fields.into_iter().all(|field| {
        field
            .coefficients
            .iter()
            .all(|coefficient| *coefficient == 0.0)
            && field.nonlinear.is_empty()
    })
}

fn identity_reset(reset: &Reset, mode: usize) -> bool {
    reset.mode == mode
        && reset.scale.iter().all(|scale| *scale == 1.0)
        && reset.shift.iter().all(|shift| *shift == 0.0)
        && reset
            .couplings
            .iter()
            .all(|row| row.iter().all(|coefficient| *coefficient == 0.0))
}

/// The Gaussian and discrete semigroups commute only when the point-process
/// rates and rewards are independent of continuous coordinates, and every
/// observable reset leaves the continuous state and physical mode unchanged.
/// This predicate selects an exact Gaussian representation of that product
/// law. The Gaussian matrix flow still has its own unclosed floating-point
/// error, which remains Unknown in `JointOperatorError`.
pub(super) fn independent_gaussian_generator(
    kernel: &JointKernel<'_>,
    flow: &str,
    prior: &JointPosterior,
) -> Result<bool> {
    if kernel.law.fifo.as_ref().is_some_and(|params| params.flow == flow)
        || kernel.law.path_risk.is_some()
        || !kernel.model.risk_budgets.is_empty()
        || kernel.mark_wealth.is_some()
        || !kernel.observation.clock_axes.is_empty()
        || !kernel.law.command_activations.is_empty()
    {
        return Ok(false);
    }
    for branch in &prior.branches {
        // Physical events can read price guards and alter slot coordinates
        // independently of the affine mark reset. Do not factor those rows.
        if kernel
            .law
            .events_of(branch.state.mode)
            .any(|(_, e)| e.flow == flow)
            || !branch.commands.is_empty()
            || !branch.pending.is_empty()
            || branch.order_keys.iter().any(Option::is_some)
        {
            return Ok(false);
        }
        let spec = kernel.model.joint_flow(&branch.state, flow)?;
        let theta_prefix = kernel.model.hidden_states - 1;
        let Some(block) = gaussian::affine_noise_block(
            spec,
            theta_prefix,
            kernel.model.dimension,
            branch.covariance.as_ref(),
        ) else {
            return Ok(false);
        };
        // The complement uses scalar flow_increment, not the matrix flow.
        // Its affine ODE must therefore be autonomous on each coordinate.
        if block.is_empty()
            || spec
                .drift
                .iter()
                .enumerate()
                .skip(theta_prefix)
                .any(|(axis, f)| {
                    !block.contains(&axis)
                        && f.coefficients
                            .iter()
                            .enumerate()
                            .any(|(j, c)| j != axis && *c != 0.0)
                })
        {
            return Ok(false);
        }
        if spec.scheduled.is_some()
            || !constant_fields(spec.hidden_rates.iter().flatten())
            || !constant_fields(spec.hidden_wealth.iter().flatten())
            || spec
                .hidden_wealth
                .iter()
                .flatten()
                .any(|field| field.intercept != 0.0)
            || !constant_fields(&spec.wealth_rate)
            || spec.wealth_rate.iter().any(|f| f.intercept != 0.0)
            || !constant_fields(&spec.variance)
            || !constant_fields(spec.factors.iter().map(|factor| &factor.variance))
            || spec.drift.iter().any(|field| {
                !field.nonlinear.is_empty()
                    || field
                        .coefficients
                        .iter()
                        .take(theta_prefix)
                        .any(|coefficient| *coefficient != 0.0)
            })
            || spec.observations.iter().any(|observation| {
                !constant_fields(observation.kernel.iter().flatten())
                    || !constant_fields(observation.wealth.iter().flatten())
                    || observation
                        .wealth
                        .iter()
                        .flatten()
                        .any(|field| field.intercept != 0.0)
                    || !identity_reset(&observation.reset, branch.state.mode)
            })
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) enum ReceivedCoordinateLaw {
    FiniteEndpoint,
    PointReset(Result<()>),
    /// Directly visible market coordinates of a packet without its own
    /// event: the endpoint diffuses them as usual and `anchor_visible`
    /// conditions it on the reported values.
    Anchored,
}

impl JointKernel<'_> {
    /// Consume one canonical source packet. On a fresh packet with coordinate
    /// evidence, a stochastic cubature hit cannot stand in for a measurement
    /// law. Without such evidence, the hybrid generator still gives a finite
    /// approximation (not a certified likelihood bound).
    pub fn condition_received(
        &self,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        observed: &[(usize, f64)],
    ) -> Result<JointTransition> {
        self.condition_canonical_received_with_projection(
            prior,
            flow,
            observation,
            time_origin_ns,
            known_mode,
            observed,
            ProjectionMode::Strict,
            None,
            |_| Ok(()),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn condition_received_with_coordinate_law<F>(
        &self,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        observed: &[(usize, f64)],
        coordinate_law: ReceivedCoordinateLaw,
        projection_mode: ProjectionMode,
        fsp_seed: Option<&projection::FilteredFspEnclosure>,
        project: F,
    ) -> Result<JointTransition>
    where
        F: FnOnce(&mut JointTransition) -> Result<()>,
    {
        self.model.condition_joint_with_evolution(
            self.law,
            prior,
            flow,
            observation,
            time_origin_ns,
            known_mode,
            if matches!(coordinate_law, ReceivedCoordinateLaw::PointReset(_)) {
                observed
            } else {
                &[]
            },
            projection_mode,
            |end, duration_ns, unobserved| {
                // The shared receipt handler checks evidence identity and
                // returns duplicates before this fresh-receipt check.
                if let ReceivedCoordinateLaw::PointReset(Err(reason)) = &coordinate_law {
                    return Err(reason.clone());
                }
                self.evolve_hybrid_with_projection(
                    prior,
                    flow,
                    end,
                    duration_ns,
                    unobserved,
                    projection_mode,
                    fsp_seed,
                    matches!(
                        observation,
                        JointObservation::NoMessage {
                            coverage_complete: true,
                            ..
                        }
                    ),
                    matches!(
                        observation,
                        JointObservation::Other { .. }
                            | JointObservation::Private { .. }
                            | JointObservation::Public { .. }
                    )
                    .then_some((
                        observation,
                        if matches!(coordinate_law, ReceivedCoordinateLaw::PointReset(_)) {
                            observed
                        } else {
                            &[]
                        },
                    )),
                )
            },
            |mut transition| {
                // The endpoint mapper transports or invalidates the evidence
                // together with the nominal state. A local command reset can
                // therefore retain its conditioned FSP measure.
                project(&mut transition)?;
                transition.operator_error.validate()?;
                let source_label = match observation {
                    JointObservation::Public { label, .. } => Some(format!("public:{label}")),
                    JointObservation::Other { label, .. } => Some(format!("other:{label}")),
                    JointObservation::Private { .. }
                    | JointObservation::Reconciliation { .. }
                    | JointObservation::NoMessage { .. } => Some("silent".into()),
                    JointObservation::Side { .. } => None,
                    JointObservation::Funding { .. } => Some("funding".into()),
                };
                if let Some(label) = source_label {
                    let allowed = self.observation.axes_for_source(
                        self.model,
                        &transition.posterior,
                        &label,
                    )?;
                    if observed.iter().any(|(axis, _)| !allowed.contains(axis)) {
                        return Err("received coordinate is not observed by this source".into());
                    }
                }
                if transition.posterior.known_mode != known_mode {
                    return Err(
                        "projected local command facts differ from canonical known mode".into(),
                    );
                }
                if observed.is_empty() {
                    return Ok(transition);
                }
                if matches!(coordinate_law, ReceivedCoordinateLaw::Anchored) {
                    let (log_likelihood, omitted_odds, common_density) =
                        self.anchor_visible(&mut transition.posterior, flow, observed)?;
                    transition.log_likelihood += log_likelihood;
                    self.refresh_known_quote_edges(&mut transition.posterior)?;
                    transition.expected_wealth = super::joint_wealth(&transition.posterior);
                    transition.operator_error = transition.operator_error.clone().with_unknown_reason(
                        "visible coordinates: Gaussian moment law of the endpoint atoms, tick-cell and density likelihood",
                    );
                    // A reported tick cell's likelihood is a probability, at
                    // most 1 on every path, the omitted ones included; the
                    // density of the other axes is the same on every path
                    // when their law is (`common_density`). Then the
                    // omitted odds are carried through that bound against
                    // the represented evidence exp(log_likelihood), and this
                    // conditioning's own omission (odds against the same
                    // retained mass) is added. A density axis whose law can
                    // differ on an omitted path leaves the bound unknown.
                    transition.support_projection = match (transition.support_projection, common_density) {
                        (Some(mut projection), Some(density)) if log_likelihood.is_finite() && density.is_finite() => {
                            let evidence = log_likelihood.exp();
                            let retained = Interval { lower: (evidence * (1.0 - 16.0 * f64::EPSILON)).max(0.0), upper: evidence * (1.0 + 16.0 * f64::EPSILON) };
                            let bound = density.exp() * (1.0 + 16.0 * f64::EPSILON);
                            projection.reweight(Some(bound), Interval::point(0.0), retained, 0.0)?;
                            if let Some(odds) = projection.upper_odds.as_mut() {
                                *odds = Interval::point(*odds).add(Interval::point(omitted_odds))?.upper;
                            }
                            Some(projection)
                        }
                        (Some(mut projection), _) => {
                            projection.upper_odds = None;
                            Some(projection)
                        }
                        (None, _) if omitted_odds > 0.0 => {
                            let mut projection = JointSupportProjection::start(&transition.posterior)?;
                            projection.upper_odds = Some(omitted_odds);
                            Some(projection)
                        }
                        (None, _) => None,
                    };
                    if let Some(projection) = transition.support_projection {
                        transition.operator_error.escaped_tail = Some(projection.probability_upper()?);
                    }
                    return Ok(transition);
                }
                if matches!(coordinate_law, ReceivedCoordinateLaw::PointReset(_)) {
                    let p = &mut transition.posterior;
                    if observed.iter().any(|&(axis, value)| {
                        p.known_coordinates.get(axis) != Some(&value)
                            || p.branches
                                .iter()
                                .any(|b| b.state.coordinates.get(axis) != Some(&value))
                    }) {
                        return Err(format!("{}: evolution:{}", qvi::OUTSIDE_SUPPORT, line!()).into());
                    }
                    self.refresh_known_quote_edges(p)?;
                    // Conditional on the selected mark variants, the payload is a point
                    // mass of one. Don't select, merge or reweight the atoms,
                    // and don't charge a second likelihood for the payload.
                    return Ok(transition);
                }
                // Evolution has already included every continuous increment and its
                // self-financing wealth. A zero-duration projection only selects the
                // actually received endpoint; it cannot advance either a second time.
                let mut conditioned = self.condition_validated_coordinates(
                    &transition.posterior,
                    flow,
                    0.0,
                    observed,
                )?;
                conditioned.log_likelihood += transition.log_likelihood;
                let support_projection = transition.support_projection.map(|mut projection| {
                    if !observed.is_empty() {
                        // Different continuous/deterministic strata may have different
                        // reference measures. No point density upper is assumed.
                        projection.upper_odds = None;
                    }
                    projection
                });
                conditioned.operator_error =
                    JointOperatorError::from_projection(support_projection);
                conditioned.support_projection = support_projection;
                Ok(conditioned)
            },
        )
    }

    pub(super) fn latent_continuous_endpoint(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        duration: f64,
    ) -> Result<JointPosterior> {
        self.latent_endpoint(prior, flow, end, duration, None)
            .map(|v| v.0)
    }

    pub(super) fn latent_endpoint(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        duration: f64,
        escaped: Option<&mut Interval>,
    ) -> Result<(JointPosterior, DiffusionMode)> {
        let _timer = qvi::profile::stage(qvi::profile::Stage::ContinuousEndpoint);
        let mut endpoint = prior.clone();
        endpoint.time = end;
        self.observation
            .advance_known_clocks(self.model, &mut endpoint, flow, duration)?;
        let diffusion_mode = if independent_gaussian_generator(self, flow, prior)? {
            DiffusionMode::Gaussian
        } else {
            if prior.branches.iter().any(|b| b.covariance.is_some()) {
                return Err("joint propagation cannot factor an incoming Gaussian through coordinate-dependent jumps or risk boundaries".into());
            }
            DiffusionMode::Cubature
        };
        let (mut raw, _) = self.diffusion_raw_with_mode(
            &endpoint,
            flow,
            duration,
            &[],
            &[],
            escaped,
            diffusion_mode,
        )?;
        if raw.len() != 1 {
            return Err("joint latent continuous step lacks a single observation group".into());
        }
        Ok((
            raw.pop().ok_or("joint continuous group absent")?.1,
            diffusion_mode,
        ))
    }

    fn evolve_hybrid_with_projection(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        duration_ns: u64,
        unobserved: bool,
        projection_mode: ProjectionMode,
        fsp_seed: Option<&projection::FilteredFspEnclosure>,
        retain_silence: bool,
        receipt: Option<(&JointObservation, &[(usize, f64)])>,
    ) -> Result<JointTransition> {
        self.law.validate(self.model)?;
        self.model.validate_joint(self.law, prior)?;
        let options = self.propagation;
        let duration = model_time(0, duration_ns)?;
        // model_time bounds the integer to 2^52. Its conversion to seconds
        // is exact iff the denominator's factor 5^9 cancels.
        let exact_receipt_clock = duration_ns.is_multiple_of(1_953_125);
        if !end.is_finite()
            || !duration.is_finite()
            || duration < 0.0
            || (duration == 0.0) != (end == prior.time)
            || end < prior.time
            || !options.maximum_step.is_finite()
            || options.maximum_step <= 0.0
            || options.maximum_steps == 0
            || !options.tolerance.is_finite()
            || options.tolerance <= 0.0
        {
            return Err("invalid joint hybrid propagation interval or capacity".into());
        }
        let receipt_time = if exact_receipt_clock {
            Interval::point(duration)
        } else {
            Interval {
                lower: duration.next_down().max(0.0),
                upper: duration.next_up(),
            }
        };
        // Reconciliation without elapsed time maps the existing enclosure
        // directly. Across a gap the finite generator advances lost packets.
        // A finite FSP is an explicit multi-event input. Ordinary point
        // posteriors, including strict projections, use the shared local
        // BirthClock path below. Projection mode controls how that path
        // records omitted mass and does not by itself justify a CME solve.
        if (duration > 0.0 || !unobserved && fsp_seed.is_some()) && fsp_seed.is_some()
        {
            // A coupled-clock solve is reserved for an incoming finite FSP
            // measure. Ordinary point posteriors use the shared local row
            // and BirthClock path below, so the most expensive continuous
            // coupling is never the default propagation route.
            if exact_receipt_clock && duration > 0.0 && fsp_seed.is_some() && receipt.is_none()
                && let Some(fsp) = self.coupled_clock_endpoint(prior, flow, duration)?
                && let Some(mut transition) = fsp.into_transition(prior, end, unobserved || retain_silence,
                    unobserved, false, true, receipt_time, crate::joint::controller::fingerprint(&(prior, fsp_seed))?, flow)?
            {
                transition.operator_error.propagation_route = Some(PropagationRoute::CoupledClockFsp);
                // Pathwise hazard quadrature is charged to the omitted submeasure.
                transition.operator_error.time_discretization = transition.operator_error.escaped_tail;
                self.model.validate_joint(self.law, &transition.posterior)?;
                return Ok(transition);
            }
            use cme_fsp::ContinuousLeg;
            let factored_public_rate = cme_fsp::public_rate_range(self.law).filter(|rates| {
                rates.upper > 0.0 && duration > 0.0 && (unobserved || match fsp_seed {
                    Some(proof) => proof.retained.iter().any(|cell| cell.mass.upper > 0.0
                        && cell.unnotified.iter().any(|cohort| cohort.presence() != 1.0)),
                    None => prior.branches.iter().any(|branch| branch.mass > 0.0
                        && branch.unnotified.iter().any(|cohort| cohort.presence() != 1.0)),
                })
            });
            let independent_gaussian = !unobserved && independent_gaussian_generator(self, flow, prior)?;
            let solve = |p: &JointPosterior, leg| {
                self.conditional_cme_fsp_with_boundary(
                    p,
                    flow,
                    receipt_time,
                    self.law.maximum_branches,
                    options.maximum_steps,
                    None,
                    leg,
                    fsp_seed,
                    unobserved,
                    factored_public_rate.is_some(),
                )
            };
            let exact = if independent_gaussian && exact_receipt_clock {
                solve(prior, ContinuousLeg::ExactAdditive)?
            } else {
                None
            };
            let exact_additive = exact.is_some();
            let rounded = independent_gaussian && !exact_additive;
            if rounded && fsp_seed.is_some() {
                return Err("incoming FSP measure has no exactly representable additive Gaussian endpoint on this leg".into());
            }
            let continuous_endpoint = if rounded {
                Some(self.latent_continuous_endpoint(prior, flow, end, duration)?)
            } else {
                None
            };
            let fsp_prior = continuous_endpoint.as_ref().unwrap_or(prior);
            let fsp = if exact_additive {
                exact
            } else {
                solve(
                    fsp_prior,
                    if rounded {
                        ContinuousLeg::RoundedEndpoint
                    } else {
                        ContinuousLeg::Stationary
                    },
                )?
            };
            if let Some(mut fsp) = fsp {
                if factored_public_rate.is_some() {
                    fsp.condition_public_endpoint(receipt_time, !unobserved)?;
                }
                let marked = receipt.filter(|_| !rounded).map(|(obs, payload)| {
                    fsp.marked_receipt(self, flow, prior, obs, payload, exact_additive)
                });
                if let Some(mut transition) =
                    fsp.into_transition(fsp_prior, end, unobserved || retain_silence && !rounded,
                        unobserved, factored_public_rate.is_some(), false, receipt_time,
                        crate::joint::controller::fingerprint(&(prior, fsp_seed))?, flow)?
                {
                    transition.operator_error.propagation_route = Some(if rounded {
                        PropagationRoute::RoundedGaussianFsp
                    } else if exact_additive {
                        PropagationRoute::ExactGaussianFsp
                    } else {
                        PropagationRoute::StationaryFsp
                    });
                    match marked {
                        Some(Ok(proof)) => transition.operator_error.filtered_fsp = Some(proof),
                        Some(Err(reason)) => {
                            transition.operator_error =
                                transition.operator_error.with_unknown_reason(reason)
                        }
                        None => (),
                    }
                    if factored_public_rate.is_some() && !unobserved {
                        transition.operator_error = transition.operator_error.with_unknown_reason(
                            "factored public PGF leaves cause-specific first arrival unresolved",
                        );
                    }
                    if rounded {
                        // The interval CME encloses the discrete row on the
                        // supplied floating-point endpoints, not Gaussian TV.
                        transition.operator_error.transition = None;
                        transition.operator_error.expected_wealth_error = None;
                        if transition.operator_error.escaped_tail != Some(0.0) {
                            transition.operator_error.wealth_tail = None;
                        }
                        transition.operator_error.continuous_spatial = None;
                        transition.operator_error.observation_likelihood = None;
                        transition.operator_error.first_arrival = None;
                        transition.operator_error.any_receipt_by_end = None;
                        transition.operator_error = transition.operator_error.with_unknown_reason(
                            "Gaussian parameter and endpoint mixture rounding are not enclosed by discrete uniformization",
                        );
                    }
                    self.model.validate_joint(self.law, &transition.posterior)?;
                    return Ok(transition);
                }
            }
        }
        if fsp_seed.is_some() && unobserved && duration > 0.0 {
            return Err("unobserved FSP continuation is outside stationary support; live anonymous PGF or coupled continuous/path dynamics require a joint gap enclosure".into());
        }
        if fsp_seed.is_some() && !unobserved {
            let mut missing = Vec::new();
            if self.law.path_risk.is_some() {
                missing.push("joint path-risk absorption");
            }
            if !self.model.risk_budgets.is_empty() {
                missing.push("joint risk-budget propagation");
            }
            if !self.observation.clock_axes.is_empty() {
                missing.push("continuous observation-clock conditioning");
            }
            if self.mark_wealth.is_some() {
                missing.push("mark-dependent path wealth");
            }
            let detail = if missing.is_empty() {
                "the current generator or numerical support".to_owned()
            } else {
                missing.join(", ")
            };
            return Err(format!(
                "no qualified killed transition from the marked posterior; missing enclosure for {detail}"
            ).into());
        }
        let mut support = match projection_mode {
            ProjectionMode::Strict => None,
            ProjectionMode::Bounded(Some(support)) => Some(support),
            ProjectionMode::Bounded(None) => Some(JointSupportProjection::start(prior)?),
        };
        let mut posterior = prior.clone();
        let (mut used_cubature, mut used_gaussian) = (false, false);
        let mut elapsed = 0.0;
        let mut log_likelihood: f64 = 0.0;
        let mut likelihood_correction: f64 = 0.0;
        // The adaptive step of the current posterior, the rule first-arrival
        // control uses: recomputed after each step, since an event inside
        // the interval can raise the hazard (Hawkes memory jumps).
        let mut steps = 0usize;
        while elapsed < duration {
            steps += 1;
            if steps > options.maximum_steps {
                return Err(format!(
                    "{}: adaptive propagation exceeds its released step count",
                    qvi::COMPUTE_DEADLINE
                )
                .into());
            }
            let bound = self.adaptive_step(&posterior, flow)?;
            let (dt, next_elapsed) =
                self.mesh_step(prior.time, end, duration, elapsed, bound)?;
            let next_time = if next_elapsed == duration {
                end
            } else {
                prior.time + next_elapsed
            };
            let mut continuous_escape = Interval::point(0.0);
            let (endpoint, mode) = self.latent_endpoint(
                &posterior,
                flow,
                next_time,
                dt,
                support.is_some().then_some(&mut continuous_escape),
            )?;
            match mode {
                DiffusionMode::Gaussian => used_gaussian = true,
                DiffusionMode::Cubature => used_cubature = true,
            }
            let (mut next, point_escape, approximation) = if support.is_some() {
                self.model.bounded_joint_point_step(
                    self.law,
                    &endpoint,
                    flow,
                    dt,
                    next_time,
                    !unobserved,
                    self.propagation.tolerance,
                )?
            } else {
                if unobserved {
                    self.model
                        .joint_unobserved_step_with(self.law, &endpoint, flow, dt, next_time, self.propagation.tolerance)?
                } else {
                    self.model
                        .joint_silent_step_with(self.law, &endpoint, flow, dt, next_time, self.propagation.tolerance)?
                }
            };
            let retained = represented_mass(&next.branches)?;
            // The missing continuous paths see a stochastic or killed point
            // row. For silence, all their mass is an upper bound on survival.
            let continuous_escape = if unobserved {
                continuous_escape
            } else {
                Interval {
                    lower: 0.0,
                    upper: continuous_escape.upper,
                }
            };
            let escaped = point_escape.add(continuous_escape)?;
            let mass_interval = retained.add(escaped)?;
            // Observed silence kills the omitted paths at least at the public
            // trade rate their shared memory implies (no hidden public sweep
            // in the omitted mass): a tighter bound on their survival than 1.
            let survival_upper = if !unobserved && support.as_ref().is_none_or(|p| !p.hidden_public_escape) {
                self.model.public_survival_upper(self.law, &next, flow, dt)?
            } else {
                1.0
            };
            if let Some(projection) = &mut support {
                projection.advance(escaped, retained, approximation, survival_upper)?;
            } else if escaped.upper > 0.0 || approximation > 0.0 {
                let mut projection = JointSupportProjection::start(&posterior)?;
                projection.advance(escaped, retained, approximation, survival_upper)?;
                support = Some(projection);
            }
            // An uncovered interval's sweeps are hidden: its omitted mass can
            // carry a Hawkes memory the represented states do not.
            if unobserved && escaped.upper > 0.0 && let Some(projection) = &mut support {
                projection.hidden_public_escape = true;
            }
            // The escape terms are valid but loose upper bounds (the birth
            // clock charges omitted mass with h^(n+1) prod(rate)/(n+1)!,
            // which ignores survival), so retained + escaped may exceed the
            // start mass without any inconsistency: the true step mass lies
            // in [retained.lower, min(1, retained.upper + escaped.upper)].
            // Only retained mass above the start mass is a contradiction
            // (shadow-a8 halted on retained 0.99148 + escape <= 0.02092).
            if unobserved {
                if mass_interval.lower < 1.0 - 1e-10 || retained.lower > 1.0 + 1e-10 {
                    return Err(
                        "unobserved hybrid mass not enclosed within conservation tolerance".into(),
                    );
                }
            } else if retained.lower > 1.0 + 1e-10 {
                return Err(format!(
                    "joint hybrid survival mass not enclosed within tolerance: retained [{:e}, {:e}] point escape <= {:e} continuous escape <= {:e} step {dt:e} s of {duration:e} s, {} branches before, {} after",
                    retained.lower, retained.upper, point_escape.upper, continuous_escape.upper,
                    posterior.branches.len(), next.branches.len()
                ));
            }
            let mass = normalize_joint(&mut next)?;
            if !unobserved {
                // Compensate the accumulation across propagation steps. The
                // individual mass, logarithm and the correction are still
                // rounded, so this is not a certified likelihood error bound.
                let term = mass.min(1.0).ln();
                let next_sum = log_likelihood + term;
                likelihood_correction += if log_likelihood.abs() >= term.abs() {
                    (log_likelihood - next_sum) + term
                } else {
                    (term - next_sum) + log_likelihood
                };
                log_likelihood = next_sum;
            }
            self.model.validate_joint(self.law, &next)?;
            posterior = next;
            elapsed = next_elapsed;
        }
        if elapsed != duration || posterior.time != end {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        let support_projection = support.filter(|projection| !projection.is_complete());
        let mut operator_error = JointOperatorError::from_projection(support_projection)
            .with_kernel_version(qvi::SparseInformationModel::version(self)?);
        operator_error.propagation_route = Some(match (used_cubature, used_gaussian) {
            (true, true) => PropagationRoute::HybridMixed,
            (true, false) => PropagationRoute::HybridCubature,
            (false, true) => PropagationRoute::HybridGaussian,
            (false, false) => PropagationRoute::ZeroDuration,
        });
        operator_error = operator_error.with_unknown_reason("hybrid endpoint propagation has no certified continuous posterior transition enclosure");
        // The finite CME/FSP route explicitly excludes these coupled states.
        // Report each missing premise on the existing operator error instead
        // of leaving consumers with only the generic hybrid limitation.
        if self.law.path_risk.is_some() {
            operator_error = operator_error.with_unknown_reason(
                "CME/FSP does not enclose the joint path-risk state and its absorption",
            );
        }
        if !self.model.risk_budgets.is_empty() {
            operator_error = operator_error.with_unknown_reason(
                "CME/FSP does not propagate risk budgets jointly with hidden states",
            );
        }
        if !self.observation.clock_axes.is_empty() {
            operator_error = operator_error.with_unknown_reason(
                "CME/FSP does not condition on continuous observation clock axes",
            );
        }
        if self.mark_wealth.is_some() {
            operator_error = operator_error.with_unknown_reason(
                "CME/FSP does not enclose mark-dependent wealth along the continuous path",
            );
        }
        if !unobserved
            && duration > 0.0
            && !matches!(projection_mode, ProjectionMode::Bounded(Some(_)))
        {
            let half = duration * 0.5;
            let offsets: &[f64] =
                if half > 0.0 && half < duration && self.law.maximum_observations >= 3 {
                    &[0.0, half, duration]
                } else {
                    &[0.0, duration]
                };
            let mut silence = None;
            if self.law.path_risk.is_some() {
                if retain_silence {
                    match self.account_hit_given_silence(prior, flow, receipt_time) {
                        Ok((p, evidence)) => {
                            operator_error.account_limit_given_silence = Some(p);
                            silence = Some(evidence);
                        }
                        Err(reason) => {
                            operator_error = operator_error
                                .with_unknown_reason(format!("silent account boundary: {reason}"))
                        }
                    }
                } else if let Some((obs, payload)) = receipt {
                    match self.boundary_at_receipt(
                        prior,
                        flow,
                        receipt_time,
                        obs,
                        payload,
                        first_arrival::PathQuery::AccountLimits {
                            include_financial: true,
                            silent_through_horizon: true,
                        },
                    ) {
                        Ok((proof, packet)) => {
                            operator_error.account_limit_at_receipt = Some(proof);
                            operator_error.marked_packet_density = Some(packet);
                        }
                        Err(reason) => {
                            operator_error = operator_error
                                .with_unknown_reason(format!("marked account boundary: {reason}"))
                        }
                    }
                }
                match self.account_limit_hit_clock(prior, flow, offsets) {
                    Ok(clock) => operator_error.account_limit_before_receipt = Some(clock),
                    Err(reason) => {
                        operator_error = operator_error
                            .with_unknown_reason(format!("account mandate boundary: {reason}"))
                    }
                }
                match self.inventory_limit_hit_clock(prior, flow, offsets) {
                    Ok(clock) => operator_error.inventory_limit_before_receipt = Some(clock),
                    Err(reason) => {
                        operator_error = operator_error
                            .with_unknown_reason(format!("inventory mandate boundary: {reason}"))
                    }
                }
            }
            if let Some(mark) = self.mark_wealth {
                let barrier = CoordinateBarrier::AtMost {
                    axis: mark.mark_axis,
                    level: 0.0,
                };
                if retain_silence {
                    match self.hit_given_silence_window(prior, flow, receipt_time, barrier, None) {
                        Ok((p, evidence)) => {
                            operator_error.nonpositive_mark_given_silence = Some(p);
                            silence = Some(evidence);
                        }
                        Err(reason) => {
                            operator_error = operator_error
                                .with_unknown_reason(format!("silent mark boundary: {reason}"))
                        }
                    }
                } else if let Some((obs, payload)) = receipt {
                    match self.boundary_at_receipt(
                        prior,
                        flow,
                        receipt_time,
                        obs,
                        payload,
                        first_arrival::PathQuery::Coordinate {
                            barrier,
                            endpoint: None,
                            silent_through_horizon: true,
                        },
                    ) {
                        Ok((proof, packet)) => {
                            operator_error.nonpositive_mark_at_receipt = Some(proof);
                            operator_error.marked_packet_density = Some(packet);
                        }
                        Err(reason) => {
                            operator_error = operator_error
                                .with_unknown_reason(format!("marked boundary: {reason}"))
                        }
                    }
                }
                match self.hit_clock_and_silence(prior, flow, barrier, offsets) {
                    Ok((event, knot_silence)) => {
                        operator_error.nonpositive_mark_before_receipt = Some(event);
                        // A forecast knot is a point query, not an enclosure
                        // of the time elapsed on a rounded canonical clock.
                        if exact_receipt_clock {
                            silence = Some(knot_silence);
                        }
                    }
                    Err(reason) => {
                        operator_error = operator_error
                            .with_unknown_reason(format!("mark positivity boundary: {reason}"));
                    }
                }
            }
            if let Some((obs, payload)) = receipt
                && operator_error.marked_density().is_none()
            {
                match self.packet_density(prior, flow, receipt_time, obs, payload) {
                    Ok(evidence) => operator_error.marked_packet_density = Some(evidence),
                    Err(reason) => {
                        operator_error = operator_error
                            .with_unknown_reason(format!("marked packet density: {reason}"))
                    }
                }
            }
            let silence =
                silence.map_or_else(|| self.silent_pdmp_enclosure(prior, flow, receipt_time), Ok);
            match silence.and_then(|true_silence| {
                let reported = first_arrival::stopped_clock(
                    Interval::point(-(log_likelihood + likelihood_correction)),
                    1.0,
                )?
                .0;
                let difference = true_silence.sub(reported)?;
                let likelihood_error = difference.lower.abs().max(difference.upper.abs()).min(1.0);
                let receipt_probability = cme_fsp::probability(
                    Interval::point(1.0).sub(true_silence)?,
                )?;
                Ok((likelihood_error, receipt_probability))
            }) {
                Ok((bound, receipt_probability)) => {
                    operator_error.observation_likelihood = Some(bound);
                    operator_error.any_receipt_by_end = Some(first_arrival::ForwardReceiptProbability {
                        prior_fingerprint: crate::joint::controller::fingerprint(&(prior, fsp_seed))?,
                        flow: flow.to_owned(),
                        origin_seconds: prior.time,
                        duration_seconds: receipt_time,
                        probability: receipt_probability,
                    });
                }
                Err(reason) => operator_error = operator_error.with_unknown_reason(reason),
            }
        }
        // This propagation loop evolves a finite endpoint law. Its step
        // tolerance is not a bound for the first event time or for competing
        // receipt/boundary hazards. Keep First-Arrival unknown until the
        // stopped semigroup has supplied a bound tied to the same generator.
        operator_error = operator_error.with_unknown_reason(if unobserved {
            "first-arrival competing risks are not certified for this survival leg"
        } else {
            "pre-receipt boundary clocks do not enclose the joint marked endpoint and stopping time"
        });
        if unobserved && duration == 0.0 {
            operator_error.filtered_fsp = fsp_seed.cloned();
        }
        Ok(JointTransition {
            expected_wealth: joint_wealth(&posterior),
            posterior,
            log_likelihood: log_likelihood + likelihood_correction,
            operator_error,
            support_projection,
        })
    }
}
