//! Time-dependent residual bounds for the verified finite joint generator.
//!
//! Write time as remaining operating seconds tau and F_i(v) as the minimum
//! or maximum of r_i^a + Q_i^a v over every verified flow. On each time cell
//! the numerical potential is affine. Its derivative and each generator row
//! are enclosed over the whole cell. The comparison principle for finite
//! conservative generators propagates the residual defect additively in the
//! sup norm. It covers predictable switching, including switching between
//! observations. For impulse resets, close both endpoint potentials over
//! the decreasing-rank transitions. The inequalities then hold throughout
//! each affine cell, and uniform residual corrections cancel in the reset
//! difference. Flows can replenish rank because bounded rates preclude an
//! infinite number of jumps before T. No discrete mesh policy is certified.
use super::{FiniteResidualDomain, hull};
use crate::Result;
use crate::joint::qvi::{SparseInformationModel, cell_enclosure::Interval};
use crate::joint::qvi_runtime::FiniteJointProof;

struct Edge {
    destination: usize,
    rate: Interval,
    reward: f64,
}

struct Row {
    operating_rate: f64,
    edges: Vec<Edge>,
    total_rate: Option<Interval>,
    reward_rate: Option<Interval>,
}

impl Row {
    /// Uniform over the entire affine time cell, including every destination.
    /// Separating rate and reward loses correlation only outwards.
    fn cell_bound(
        &self,
        source: usize,
        before: &[f64],
        after: &[f64],
        values: Interval,
    ) -> Option<Interval> {
        let (total_rate, reward_rate) = self.total_rate.zip(self.reward_rate)?;
        let source_values = Interval {
            lower: before[source].min(after[source]),
            upper: before[source].max(after[source]),
        };
        // A coarse global hull can overflow even when the exact row is
        // finite. In that case keep the action and evaluate its endpoints.
        reward_rate
            .add(total_rate.mul(values.sub(source_values).ok()?).ok()?)
            .ok()
    }

    fn evaluate(&self, source: usize, values: &[f64]) -> Result<Interval> {
        self.edges
            .iter()
            .try_fold(Interval::point(self.operating_rate), |value, edge| {
                let increment = Interval::point(edge.reward).add(
                    Interval::point(values[edge.destination])
                        .sub(Interval::point(values[source]))?,
                )?;
                value.add(edge.rate.mul(increment)?)
            })
    }
}

#[derive(Clone, Copy)]
enum Extremum {
    Minimum,
    Maximum,
}

impl Extremum {
    fn combine(self, first: Interval, next: Interval) -> Interval {
        match self {
            Self::Minimum => Interval {
                lower: first.lower.min(next.lower),
                upper: first.upper.min(next.upper),
            },
            Self::Maximum => Interval {
                lower: first.lower.max(next.lower),
                upper: first.upper.max(next.upper),
            },
        }
    }
}

struct ImpulseClosure<'a> {
    graph: &'a FiniteJointProof,
    /// Only sources of impulses, with destinations processed first.
    order: Vec<(u64, usize)>,
}

impl ImpulseClosure<'_> {
    fn apply(&self, extremum: Extremum, values: &mut [f64]) -> Result<()> {
        for &(_, source) in &self.order {
            for edge in self.graph.impulses[source].values() {
                let value = edge.reward.add(Interval::point(values[edge.destination]))?;
                values[source] = match extremum {
                    Extremum::Minimum => values[source].min(value.lower),
                    Extremum::Maximum => values[source].max(value.upper),
                };
            }
        }
        Ok(())
    }
}

struct Potential {
    values: Vec<f64>,
    error: Interval,
    extremum: Extremum,
}

impl Potential {
    fn new(
        disposal: &[Interval],
        extremum: Extremum,
        closure: &ImpulseClosure<'_>,
    ) -> Result<Self> {
        if !closure.order.is_empty() {
            let mut values = disposal
                .iter()
                .map(|bound| match extremum {
                    Extremum::Minimum => bound.lower,
                    Extremum::Maximum => bound.upper,
                })
                .collect::<Vec<_>>();
            closure.apply(extremum, &mut values)?;
            return Ok(Self {
                values,
                error: Interval::point(0.0),
                extremum,
            });
        }
        let values: Vec<_> = disposal
            .iter()
            .map(|g| 0.5 * g.lower + 0.5 * g.upper)
            .collect();
        let mut error = None;
        for (g, value) in disposal.iter().zip(&values) {
            hull(&mut error, g.sub(Interval::point(*value))?);
        }
        Ok(Self {
            values,
            error: error.ok_or("empty finite controlled terminal domain")?,
            extremum,
        })
    }

    /// Certify action dominance on the whole cell before skipping an exact
    /// endpoint evaluation. Bounds that overlap always retain the action.
    fn rate(
        &self,
        source: usize,
        rows: &[Row],
        before: &[f64],
        after: &[f64],
        values: Interval,
    ) -> Result<Interval> {
        let bounds = rows
            .iter()
            .map(|row| row.cell_bound(source, before, after, values))
            .collect::<Vec<_>>();
        let first = bounds
            .iter()
            .enumerate()
            .filter_map(|(index, bound)| bound.map(|value| (index, value)))
            .reduce(|best, next| {
                let preferable = match self.extremum {
                    Extremum::Minimum => next.1.lower < best.1.lower,
                    Extremum::Maximum => next.1.upper > best.1.upper,
                };
                if preferable { next } else { best }
            })
            .map_or(0, |(index, _)| index);
        let first_row = rows
            .get(first)
            .ok_or("finite controlled state has no legal flow")?;
        let evaluate = |row: &Row| -> Result<Interval> {
            let initial = row.evaluate(source, before)?;
            let final_value = row.evaluate(source, after)?;
            Ok(Interval {
                lower: initial.lower.min(final_value.lower),
                upper: initial.upper.max(final_value.upper),
            })
        };
        let mut rate = evaluate(first_row)?;
        for (index, (row, bound)) in rows.iter().zip(bounds).enumerate() {
            let dominated = bound.is_some_and(|bound| match self.extremum {
                Extremum::Minimum => bound.lower > rate.upper,
                Extremum::Maximum => bound.upper < rate.lower,
            });
            if index != first && !dominated {
                rate = self.extremum.combine(rate, evaluate(row)?);
            }
        }
        Ok(rate)
    }

    /// Time-independent comparison when the refinement budget cannot fit a
    /// mesh cell. The terminal potential already respects every impulse reset.
    /// Adding a state-independent linear time correction leaves those reset
    /// inequalities unchanged. Its slope need only bound the generator rows
    /// on the stationary potential; no Euler predictor or time mesh is needed.
    fn stationary(&self, rows: &[Vec<Row>], horizon: Interval) -> Result<Vec<Interval>> {
        let values = potential_range(&self.values, &self.values)?;
        let mut slope = None;
        for (i, actions) in rows.iter().enumerate() {
            hull(
                &mut slope,
                self.rate(i, actions, &self.values, &self.values, values)?,
            );
        }
        let offset = self
            .error
            .add(horizon.mul(slope.ok_or("empty stationary continuation")?)?)?;
        self.values
            .iter()
            .map(|&v| Interval::point(v).add(offset))
            .collect()
    }

    /// The candidate endpoint is only a potential. All arithmetic and time
    /// discretization defects are recovered by verifying its affine path.
    fn advance(
        &mut self,
        rows: &[Vec<Row>],
        closure: &ImpulseClosure<'_>,
        seconds: Interval,
        take: Interval,
    ) -> Result<Vec<Interval>> {
        if seconds.lower <= 0.0 || take.lower < 0.0 || take.upper > seconds.upper {
            return Err("invalid finite controlled potential time cell".into());
        }
        let midpoint = |value: Interval| 0.5 * value.lower + 0.5 * value.upper;
        let initial_range = potential_range(&self.values, &self.values)?;
        let mut next: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(source, actions)| {
                let value = self.values[source]
                    + midpoint(seconds)
                        * midpoint(self.rate(
                            source,
                            actions,
                            &self.values,
                            &self.values,
                            initial_range,
                        )?);
                if !value.is_finite() {
                    return Err("finite controlled potential overflow".into());
                }
                Ok(value)
            })
            .collect::<Result<_>>()?;
        closure.apply(self.extremum, &mut next)?;
        let values = potential_range(&self.values, &next)?;
        let mut defect = None;
        for (source, actions) in rows.iter().enumerate() {
            // For each fixed action its row is affine along the potential.
            // First enclose that row over the cell, then take the extremum.
            // Taking only the extremal endpoint rows can miss a switching
            // surface in the interior of the cell.
            let rates = self.rate(source, actions, &self.values, &next, values)?;
            let derivative = Interval::point(next[source])
                .sub(Interval::point(self.values[source]))?
                .div_positive(seconds)?;
            hull(&mut defect, rates.sub(derivative)?);
        }
        let defect = defect.ok_or("empty finite controlled potential")?;
        let fraction = take.div_positive(seconds)?;
        let fraction = Interval {
            lower: fraction.lower.max(0.0),
            upper: fraction.upper.min(1.0),
        };
        fraction.validate()?;
        let error = self.error.add(take.mul(defect)?)?;
        let bounds = self
            .values
            .iter()
            .zip(&next)
            .map(|(before, after)| {
                Interval::point(*before)
                    .add(fraction.mul(Interval::point(*after).sub(Interval::point(*before))?)?)?
                    .add(error)
            })
            .collect::<Result<_>>()?;
        self.error = self.error.add(seconds.mul(defect)?)?;
        self.values = next;
        Ok(bounds)
    }
}

/// Affine interpolation stays in the hull of all endpoint coordinates.
fn potential_range(before: &[f64], after: &[f64]) -> Result<Interval> {
    let mut range = None;
    for &value in before.iter().chain(after) {
        hull(&mut range, Interval::point(value));
    }
    let range = range.ok_or("empty finite controlled potential")?;
    range.validate()?;
    Ok(range)
}

/// Enclose both extremal values through the absolute T and the actual fixed g.
/// The graph encloses the released flows and impulses and their disposal
/// closure. Live policy scope and risk are certified separately.
/// The work budget changes potential accuracy only. A coarser potential still
/// receives the full residual correction over every continuous time cell.
pub(super) fn enclose(domain: &FiniteResidualDomain<'_>) -> Result<Vec<Interval>> {
    let graph = &domain.graph;
    let mut rows = Vec::with_capacity(graph.rows.len());
    let mut work = 0usize;
    for actions in &graph.rows {
        let mut state_rows = Vec::with_capacity(actions.len());
        for row in actions.values() {
            let edges = row
                .rates
                .iter()
                .map(|edge| {
                    edge.rate.validate()?;
                    if edge.rate.lower < 0.0 {
                        return Err("negative finite controlled transition rate".into());
                    }
                    Ok(Edge {
                        destination: graph.state_index(&domain.policy.kernel, &edge.state)?,
                        rate: edge.rate,
                        reward: edge.reward,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let total_rate = edges
                .iter()
                .try_fold(Interval::point(0.0), |sum, edge| sum.add(edge.rate))
                .ok();
            let reward_rate = edges
                .iter()
                .try_fold(Interval::point(row.operating_rate), |sum, edge| {
                    sum.add(edge.rate.mul(Interval::point(edge.reward))?)
                })
                .ok();
            // Worst case keeps every action. Both potentials evaluate two
            // endpoints for both predictor and residual, plus cheap bounds
            // and linear candidate selection. Pruning never buys more steps.
            let row_work = edges
                .len()
                .checked_add(1)
                .and_then(|count| count.checked_mul(16))
                .ok_or("finite controlled work budget overflow")?;
            work = work
                .checked_add(row_work)
                .ok_or("finite controlled work budget overflow")?;
            state_rows.push(Row {
                operating_rate: row.operating_rate,
                edges,
                total_rate,
                reward_rate,
            });
        }
        rows.push(state_rows);
    }
    let mut order = Vec::new();
    for (index, impulses) in graph.impulses.iter().enumerate() {
        if !impulses.is_empty() {
            order.push((
                domain
                    .policy
                    .kernel
                    .intervention_rank(&graph.states[index])?,
                index,
            ));
            work = work
                .checked_add(
                    impulses
                        .len()
                        .checked_mul(2)
                        .ok_or("finite impulse closure budget overflow")?,
                )
                .ok_or("finite impulse closure budget overflow")?;
        }
    }
    order.sort_unstable();
    let closure = ImpulseClosure { graph, order };
    let runtime = &domain.policy.artifact.joint;
    let steps =
        (runtime.options.maximum_outcomes / work.max(1)).min(runtime.propagation.maximum_steps);
    if domain.seconds.lower < 0.0 || domain.seconds.upper <= 0.0 {
        return Err("invalid finite controlled horizon or capacity".into());
    }
    let mut lower = Potential::new(&graph.disposal, Extremum::Minimum, &closure)?;
    let mut upper = Potential::new(&graph.disposal, Extremum::Maximum, &closure)?;
    if steps == 0 {
        return lower
            .stationary(&rows, domain.seconds)?
            .into_iter()
            .zip(upper.stationary(&rows, domain.seconds)?)
            .map(|(lo, hi)| {
                let bound = Interval {
                    lower: lo.lower,
                    upper: hi.upper,
                };
                bound.validate()?;
                Ok(bound)
            })
            .collect();
    }
    let mut start = 0.0;
    let mut answer: Option<Vec<Interval>> = None;
    for step in 1..=steps {
        let end = if step == steps {
            domain.seconds.upper
        } else {
            domain.seconds.upper * (step as f64 / steps as f64)
        };
        if !end.is_finite() || end <= start {
            return Err("finite controlled time mesh lost progress".into());
        }
        let duration = Interval::point(end).sub(Interval::point(start))?;
        let overlaps = end >= domain.seconds.lower;
        let take = if overlaps {
            Interval {
                lower: domain.seconds.lower.max(start),
                upper: domain.seconds.upper.min(end),
            }
            .sub(Interval::point(start))?
        } else {
            duration
        };
        let take = Interval {
            lower: take.lower.max(0.0),
            upper: take.upper.min(duration.upper),
        };
        let lo = lower.advance(&rows, &closure, duration, take)?;
        let hi = upper.advance(&rows, &closure, duration, take)?;
        if overlaps {
            let values: Vec<_> = lo
                .iter()
                .zip(&hi)
                .map(|(lo, hi)| {
                    let value = Interval {
                        lower: lo.lower,
                        upper: hi.upper,
                    };
                    value.validate()?;
                    Ok(value)
                })
                .collect::<Result<_>>()?;
            if let Some(answer) = &mut answer {
                for (previous, value) in answer.iter_mut().zip(values) {
                    previous.lower = previous.lower.min(value.lower);
                    previous.upper = previous.upper.max(value.upper);
                }
            } else {
                answer = Some(values);
            }
        }
        start = end;
    }
    answer.ok_or("finite controlled horizon absent from time mesh".into())
}
