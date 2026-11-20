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
use super::conditional_cme::{Coverage, Dynamics};
use super::projection::ProjectionMode;
use super::*;
use crate::joint::qvi::cell_enclosure::Interval;

pub(super) const VERSION: &str = "joint-hybrid-cell-v5-conditional-jump-cme";

/// Absolute mass of paths that have stayed silent and inside each FSP grid,
/// plus an upper bound on paths that first left any grid before a receipt.
/// The post-exit dynamics need not be stationary or even represented here.
struct CmeSilence {
    retained: Interval,
    first_exit_upper: f64,
}

impl CmeSilence {
    fn advance(self, retained: Interval, first_exit_upper: f64) -> Result<Self> {
        let new_exit =
            Interval::point(self.retained.upper).mul(Interval::point(first_exit_upper))?;
        let exited = Interval::point(self.first_exit_upper).add(new_exit)?;
        Ok(Self {
            retained: probability_interval(self.retained.mul(retained)?),
            first_exit_upper: exited.upper.min(1.0),
        })
    }

    fn likelihood(self) -> Result<Interval> {
        let total = self.retained.add(Interval {
            lower: 0.0,
            upper: self.first_exit_upper,
        })?;
        Ok(probability_interval(total))
    }
}

struct HybridCell {
    survivor: JointPosterior,
    point_escape: Interval,
    continuous_escape: Interval,
    retained_mass: Option<Interval>,
    maximum_new_notifications: Option<u64>,
}

pub(super) struct StoppedCell {
    pub representative: JointPosterior,
    pub survivor: JointPosterior,
    pub emissions: Vec<(String, Vec<JointBranch>)>,
    /// Local first-arrival CME/FSP bound for the incoming submeasure.
    /// None means the hybrid path supplied no corresponding proof.
    pub first_arrival_numerical_error: Option<f64>,
}

/// Encloses the exact sum of the *stored binary64* atom masses, before
/// normalization. The bounded accumulator books its own merge deficits.
/// Products before insertion and paths outside the grid have separate errors.
pub(super) fn represented_mass(branches: &[JointBranch]) -> Result<Interval> {
    let mut total = Interval::point(0.0);
    for branch in branches {
        if !branch.mass.is_finite() || branch.mass < 0.0 {
            return Err("invalid unnormalized hybrid atom mass".into());
        }
        total = total.add(Interval::point(branch.mass))?;
    }
    Ok(total)
}

#[derive(Clone, Copy)]
pub(super) enum ReceivedCoordinateLaw {
    FiniteEndpoint,
    PointReset,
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
            |_| Ok(()),
        )
    }

    /// The projection callback may bind authoritative order identities and
    /// known order prices from this packet. It runs after physical evidence
    /// and before endpoint coordinates/quote edges are selected. It must not
    /// advance time, alter latent weights, or perform another filter update.
    /// Duplicate notifications retain their idempotent path without invoking it.
    #[cfg(test)]
    pub(crate) fn condition_received_with_projection<F>(
        &self,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        observed: &[(usize, f64)],
        project: F,
    ) -> Result<JointTransition>
    where
        F: FnOnce(&mut JointPosterior) -> Result<()>,
    {
        self.condition_received_with_coordinate_law(
            prior,
            flow,
            observation,
            time_origin_ns,
            known_mode,
            observed,
            ReceivedCoordinateLaw::FiniteEndpoint,
            ProjectionMode::Strict,
            project,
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
        project: F,
    ) -> Result<JointTransition>
    where
        F: FnOnce(&mut JointPosterior) -> Result<()>,
    {
        let plain_silence = observed.is_empty()
            && matches!(
                observation,
                JointObservation::NoMessage {
                    coverage_complete: true,
                    ..
                }
            );
        let no_coordinate_receipt = observed.is_empty()
            && matches!(
                observation,
                JointObservation::Public { .. } | JointObservation::Private { .. }
            );
        self.model.condition_joint_with_evolution(
            self.law,
            prior,
            flow,
            observation,
            time_origin_ns,
            known_mode,
            if matches!(coordinate_law, ReceivedCoordinateLaw::PointReset) {
                observed
            } else {
                &[]
            },
            projection_mode,
            |end, duration, unobserved| {
                // The shared receipt handler checks evidence identity and
                // returns duplicates before this fresh-receipt check.
                if matches!(coordinate_law, ReceivedCoordinateLaw::PointReset) {
                    self.validate_canonical_point_reset(flow, observation, observed)?;
                }
                self.evolve_hybrid_with_projection(
                    prior,
                    flow,
                    end,
                    duration,
                    unobserved,
                    projection_mode,
                    plain_silence,
                )
            },
            |mut transition| {
                project(&mut transition.posterior)?;
                let source_label = match observation {
                    JointObservation::Public { label, .. } => Some(format!("public:{label}")),
                    JointObservation::Other { label, .. } => Some(format!("other:{label}")),
                    JointObservation::Private { .. }
                    | JointObservation::Reconciliation { .. }
                    | JointObservation::NoMessage { .. } => Some("silent".into()),
                    JointObservation::Side { .. } => None,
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
                if plain_silence || no_coordinate_receipt {
                    // No separate coordinate measurement. Preserve the
                    // posterior and accounting of the complete receipt.
                    self.refresh_known_quote_edges(&mut transition.posterior)?;
                    return Ok(transition);
                }
                if matches!(coordinate_law, ReceivedCoordinateLaw::PointReset) {
                    let p = &mut transition.posterior;
                    if observed.iter().any(|&(axis, value)| {
                        p.known_coordinates.get(axis) != Some(&value)
                            || p.branches
                                .iter()
                                .any(|b| b.state.coordinates.get(axis) != Some(&value))
                    }) {
                        return Err(qvi::OUTSIDE_SUPPORT.into());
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
                conditioned.operator_error = transition
                    .operator_error
                    .after_unenclosed_conditioning()
                    .with_projection(support_projection);
                conditioned.support_projection = support_projection;
                Ok(conditioned)
            },
        )
    }

    fn latent_endpoint(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        duration: f64,
        escaped: Option<&mut Interval>,
    ) -> Result<JointPosterior> {
        let mut endpoint = prior.clone();
        endpoint.time = end;
        self.observation
            .advance_known_clocks(self.model, &mut endpoint, flow, duration)?;
        let (mut raw, _) = self.diffusion_raw_with_mode(
            &endpoint,
            flow,
            duration,
            &[],
            &[],
            escaped,
            DiffusionMode::Cubature,
        )?;
        if raw.len() != 1 {
            return Err("joint latent continuous step lacks a single observation group".into());
        }
        Ok(raw.pop().ok_or("joint continuous group absent")?.1)
    }

    /// One released continuous/point split. The point step and the receipt
    /// marks read the same pre-jump endpoint with clocks, wealth and risk
    /// advanced once.
    fn split_hybrid_cell(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        dt: f64,
        coverage: Coverage,
        bounded: bool,
    ) -> Result<HybridCell> {
        let mut continuous_escape = Interval::point(0.0);
        let endpoint = self.latent_endpoint(
            prior,
            flow,
            end,
            dt,
            bounded.then_some(&mut continuous_escape),
        )?;
        let jump = self.conditional_cme_step(
            &endpoint,
            flow,
            end,
            dt,
            coverage,
            bounded,
            Dynamics::FrozenJump,
        )?;
        let (survivor, point_escape, retained_mass, maximum_new_notifications) = match jump {
            Some(jump) => (
                jump.survivor,
                jump.escaped_tail,
                Some(jump.retained_mass),
                jump.maximum_new_notifications,
            ),
            None => {
                let (survivor, escaped) = self
                    .model
                    .joint_point_step(self.law, &endpoint, flow, dt, coverage, bounded)?;
                (survivor, escaped, None, Some(1))
            }
        };
        Ok(HybridCell {
            survivor,
            point_escape,
            continuous_escape,
            retained_mass,
            maximum_new_notifications,
        })
    }

    /// Apply the stopped row to a silent submeasure from the same
    /// observed-silence kernels as the filter. Outside the finite CME domain,
    /// use the released moving-coordinate split. Propagate numerical failures
    /// from either method to the caller.
    pub(super) fn stopped_cell(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        dt: f64,
    ) -> Result<StoppedCell> {
        if let Some(cme) =
            self.conditional_cme_arrival(prior, flow, end, dt, Dynamics::Stationary)?
        {
            return Ok(StoppedCell {
                representative: cme.survivor.with_branches(Vec::new()),
                survivor: cme.survivor,
                emissions: cme.emissions,
                first_arrival_numerical_error: Some(cme.l1_error),
            });
        }
        let endpoint = self.latent_endpoint(prior, flow, end, dt, None)?;
        if let Some(jump) =
            self.conditional_cme_arrival(&endpoint, flow, end, dt, Dynamics::FrozenJump)?
        {
            return Ok(StoppedCell {
                representative: endpoint,
                survivor: jump.survivor,
                emissions: jump.emissions,
                // The occupation is enclosed for the frozen jump leg. The
                // continuous/cubature and splitting error is still unknown.
                first_arrival_numerical_error: None,
            });
        }
        let (survivor, _) = self.model.joint_point_step(
            self.law,
            &endpoint,
            flow,
            dt,
            Coverage::Observed,
            false,
        )?;
        let mut emissions = self.predicted_emissions(&endpoint, flow, Some(dt))?;
        for (_, branches) in &mut emissions {
            for branch in branches {
                branch.mass = positive_product(branch.mass, dt)?;
            }
        }
        Ok(StoppedCell {
            representative: endpoint,
            survivor,
            emissions,
            first_arrival_numerical_error: None,
        })
    }

    /// Evolve without exposing numerical substep coordinates to the strategy.
    /// `unobserved` denotes missing source coverage and reinjects notifications
    /// as lost/unobserved paths. Otherwise observable arrivals kill mass.
    #[cfg(test)]
    pub(super) fn evolve_hybrid(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        duration: f64,
        unobserved: bool,
    ) -> Result<JointTransition> {
        self.evolve_hybrid_with_projection(
            prior,
            flow,
            end,
            duration,
            unobserved,
            ProjectionMode::Strict,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn evolve_hybrid_with_projection(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        duration: f64,
        unobserved: bool,
        projection_mode: ProjectionMode,
        plain_silence: bool,
    ) -> Result<JointTransition> {
        self.law.validate(self.model)?;
        self.model.validate_joint(self.law, prior)?;
        let options = self.propagation;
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
        let bounded = matches!(projection_mode, ProjectionMode::Bounded(_));
        let coverage = if unobserved {
            Coverage::Missing
        } else {
            Coverage::Observed
        };
        let mut support = match projection_mode {
            ProjectionMode::Strict => None,
            ProjectionMode::Bounded(Some(support)) => Some(support),
            ProjectionMode::Bounded(None) => Some(JointSupportProjection::start(prior)?),
        };
        let mut silence_probability = (plain_silence
            && !unobserved
            && support.is_none_or(JointSupportProjection::is_complete))
        .then_some(CmeSilence {
            retained: Interval::point(1.0),
            first_exit_upper: 0.0,
        });
        let mut posterior = prior.clone();
        let mut elapsed = 0.0;
        let mut log_likelihood: f64 = 0.0;
        let mut likelihood_correction: f64 = 0.0;
        // Half-L1 error against the normalized reference for the traversed
        // CME substeps. Keep the stored mass defect so the bound composes
        // even when the rounded weights do not sum to exactly one.
        let mut conditional_cme_numerical = represented_mass(&prior.branches)
            .and_then(|mass| mass.sub(Interval::point(1.0)))
            .and_then(|defect| {
                Interval::point(defect.upper.max(-defect.lower)).mul(Interval::point(0.5))
            })
            .ok();
        // Same released clock as first-arrival control, independent of support.
        for dt in self.propagation_mesh(prior.time, end, duration)? {
            let next_elapsed = if dt >= duration - elapsed {
                duration
            } else {
                elapsed + dt
            };
            let next_time = if next_elapsed == duration {
                end
            } else {
                prior.time + next_elapsed
            };
            // The conditional CME is valid for the represented atoms even
            // when the projection ledger already contains omitted support.
            // Its interval survivor mass is kept separate from the midpoint
            // endpoint masses so the ledger never treats a point estimate as
            // a retained-mass lower bound.
            let finite = self.conditional_cme_step(
                &posterior,
                flow,
                next_time,
                dt,
                coverage,
                bounded,
                Dynamics::Stationary,
            )?;
            let (
                mut next,
                point_escape,
                continuous_escape,
                cme_retained,
                max_notifications,
                local_cme_error,
                closed_cme_domain,
            ) = if let Some(cme) = finite {
                (
                    cme.survivor,
                    cme.escaped_tail,
                    Interval::point(0.0),
                    Some(cme.retained_mass),
                    cme.maximum_new_notifications,
                    Some(cme.numerical_error),
                    cme.closed_domain,
                )
            } else {
                let cell =
                    self.split_hybrid_cell(&posterior, flow, next_time, dt, coverage, bounded)?;
                (
                    cell.survivor,
                    cell.point_escape,
                    cell.continuous_escape,
                    cell.retained_mass,
                    cell.maximum_new_notifications,
                    None,
                    false,
                )
            };
            let retained = cme_retained.unwrap_or(represented_mass(&next.branches)?);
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
            // Strict capacity handling also has a finite Poisson tail.
            // Create its ledger before normalization, without changing the
            // released strict/bounded policy for later physical point rows.
            if support.is_none() && escaped.upper > 0.0 {
                support = Some(JointSupportProjection::start(&posterior)?);
            }
            if let Some(projection) = &mut support {
                projection.advance(escaped, retained, max_notifications)?;
            }
            if unobserved {
                if mass_interval.lower < 1.0 - 1e-10 || mass_interval.upper > 1.0 + 1e-10 {
                    return Err(
                        "unobserved hybrid mass not enclosed within conservation tolerance".into(),
                    );
                }
            } else if mass_interval.upper > 1.0 + 1e-10 {
                return Err("joint hybrid survival mass not enclosed within tolerance".into());
            }
            // Bound the incoming L1 defect before applying the retained
            // substochastic row, or its complementary first-exit channel.
            let incoming_error = conditional_cme_numerical
                .and_then(|previous| previous.mul(Interval::point(2.0)).ok());
            let raw_error = incoming_error
                .zip(local_cme_error)
                .and_then(|(incoming, local)| incoming.add(local).ok());
            let enclosed_total = raw_error.and_then(|_| represented_mass(&next.branches).ok());
            let (mass, normalization_roundoff) =
                normalize_joint_with_roundoff(&mut next, enclosed_total)?;
            let mass_and_error = enclosed_total.zip(raw_error);
            silence_probability = silence_probability
                .zip(mass_and_error)
                .zip(incoming_error)
                .and_then(|((joint, (stored_mass, error)), incoming)| {
                    let radius = Interval {
                        lower: -error.upper,
                        upper: error.upper,
                    };
                    let conditional = probability_interval(stored_mass.add(radius).ok()?);
                    let exit_upper = if closed_cme_domain {
                        0.0
                    } else {
                        // First exit is measured on the same unnormalized
                        // survivor process, with observed arrivals killing
                        // paths before exit. The channel has L1 norm at most 1.
                        point_escape.add(incoming).ok()?.upper.min(1.0)
                    };
                    joint.advance(conditional, exit_upper).ok()
                });
            conditional_cme_numerical = mass_and_error.zip(normalization_roundoff).and_then(
                |((stored_mass, raw_error), roundoff)| {
                    if raw_error.upper >= stored_mass.lower {
                        // The reference conditioning denominator may be zero.
                        return None;
                    }
                    // If q and q̂ differ by at most e in L1, their exact
                    // normalizations differ by at most 2e / sum(q̂) in L1.
                    let error = raw_error
                        .div_positive(stored_mass)
                        .ok()?
                        .add(roundoff)
                        .ok()?;
                    (error.upper <= 1.0).then_some(error)
                },
            );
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
        let log_likelihood = log_likelihood + likelihood_correction;
        let mut operator_error = JointOperatorError::from_projection(
            support.filter(|projection| !projection.is_complete()),
        );
        if duration > 0.0 {
            // The accumulated enclosure covers the normalized survivor of
            // the finite killed semigroup. A hybrid substep breaks this
            // enclosure, leaving both fields unknown.
            let numerical_error = conditional_cme_numerical.map(|error| error.upper);
            operator_error.transition = numerical_error;
            operator_error.conditional_cme_numerical = numerical_error;
        }
        operator_error.observation_likelihood = silence_probability.and_then(|silent| {
            let probability = silent.likelihood().ok()?;
            // Compare with the likelihood encoded by the actual stored log,
            // including log evaluation and accumulated sum roundoff.
            if !log_likelihood.is_finite() || log_likelihood > 0.0 {
                return None;
            }
            let (encoded, _) =
                first_arrival::stopped_clock(Interval::point(-log_likelihood), 1.0).ok()?;
            let error = probability.sub(probability_interval(encoded)).ok()?;
            Some(error.upper.max(-error.lower).min(1.0))
        });
        operator_error.validate()?;
        Ok(JointTransition {
            expected_wealth: joint_wealth(&posterior),
            posterior,
            log_likelihood,
            operator_error,
            support_projection: support.filter(|projection| !projection.is_complete()),
        })
    }
}

fn probability_interval(interval: Interval) -> Interval {
    Interval {
        lower: interval.lower.clamp(0.0, 1.0),
        upper: interval.upper.clamp(0.0, 1.0),
    }
}
