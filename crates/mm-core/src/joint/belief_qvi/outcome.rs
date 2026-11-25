//! Open-loop physical outcomes of an order generation through a decision-relative horizon.
//! Notification emission is marginalized. The path label is updated at physical birth,
//! before the filtering measure compacts equivalent pending notification histories.
use super::super::parametric::CatalogCommandAction;
use super::*;
use qvi::SparseInformationModel;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct OrderPath {
    pub filled_atoms: i64,
    pub fill_price_times_quantity_atoms: i128,
    /// Positive mesh steps numbered from one. A time identifies the right edge of a bin.
    pub first_fill_step: Option<usize>,
    /// Inventory after all legs of the first physical event filling this generation.
    pub inventory_after_first_fill_lots: Option<i64>,
    pub inventory_after_last_fill_lots: Option<i64>,
    pub cancel_effect_step: Option<usize>,
}

impl OrderPath {
    fn advance(
        &mut self,
        law: &JointLaw,
        order: &JointOrderIdentity,
        source: &JointBranch,
        next: &JointBranch,
        step: usize,
    ) -> Result<()> {
        for packet in next.pending.iter().skip(source.pending.len()) {
            for leg in packet.fills.iter().filter(|leg| &leg.order.key == order) {
                let px =
                    pending_fill_price(leg)?.ok_or("forecast needs a bound execution price")?;
                let inventory = law.catalog[next.state.mode].inventory_lots;
                self.inventory_after_first_fill_lots.get_or_insert(inventory);
                self.inventory_after_last_fill_lots = Some(inventory);
                self.first_fill_step.get_or_insert(step);
                self.filled_atoms = self
                    .filled_atoms
                    .checked_add(leg.quantity_atoms)
                    .ok_or("forecast fill overflow")?;
                self.fill_price_times_quantity_atoms = self
                    .fill_price_times_quantity_atoms
                    .checked_add(i128::from(px) * i128::from(leg.quantity_atoms))
                    .ok_or("forecast notional overflow")?;
            }
        }
        for (index, command) in source.commands.iter().enumerate() {
            if command
                .target
                .as_ref()
                .is_some_and(|target| &target.key == order)
                && matches!(
                    law.catalog[source.state.mode].commands[index].action,
                    CatalogCommandAction::Cancel { .. }
                )
                && source.command_effects[index] == CommandEffect::NotEffective
                && next
                    .commands
                    .iter()
                    .zip(&next.command_effects)
                    .any(|(c, e)| c.identity == command.identity && *e == CommandEffect::Effective)
            {
                self.cancel_effect_step.get_or_insert(step);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Serialize)]
pub struct OutcomeCell {
    pub path: OrderPath,
    pub inventory_lots: i64,
    /// Contains mass, future coordinates, covariance, wealth moment and path risk.
    pub branch: JointBranch,
}

#[derive(Debug, Serialize)]
pub struct JointOutcome {
    pub kernel_version: String,
    pub order: JointOrderBinding,
    pub flow: String,
    pub start: f64,
    pub step_end_times: Vec<f64>,
    pub mark_axis: usize,
    pub price_atoms_per_tick: i64,
    pub cells: Vec<OutcomeCell>,
    pub fill_probability: f64,
    /// Joint probability of a fill and negative signed horizon markout.
    pub fill_and_adverse_probability: f64,
    /// Decision-horizon mark minus this path's execution VWAP, signed by order side, in ticks.
    pub conditional_markout_ticks: Option<f64>,
    /// Discretization and arithmetic error of the nominal path prediction.
    pub numerical_error_upper: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct BundleCell {
    /// Order-aligned physical fills and cancellations on this single path.
    pub paths: Vec<OrderPath>,
    pub inventory_lots: i64,
    pub branch: JointBranch,
}
#[derive(Clone, Debug, Default, Serialize)]
pub struct ConditionalPrediction {
    pub fill_probability: f64,
    /// Joint probability of a fill and negative signed horizon markout.
    pub fill_and_adverse_probability: f64,
    pub conditional_markout_ticks: Option<f64>,
    /// Unsigned horizon mark minus the mark visible at the decision cut, conditional on a fill.
    pub conditional_price_change_ticks: Option<f64>,
}
#[derive(Debug, Serialize)]
pub struct BundleOutcome {
    pub kernel_version: String,
    pub flow: String,
    pub start: f64,
    pub step_end_times: Vec<f64>,
    pub mark_axis: usize,
    pub price_atoms_per_tick: i64,
    pub orders: Vec<JointOrderBinding>,
    pub predictions: Vec<ConditionalPrediction>,
    pub cells: Vec<BundleCell>,
    pub numerical_error_upper: Option<f64>,
}
impl JointKernel<'_> {
    /// The caller supplies the actual prepared action successor (or Keep root).
    /// Follow the specified flow for the whole horizon with no intervening decision.
    pub fn order_outcome(
        &self,
        root: &JointPosterior,
        order: &JointOrderBinding,
        flow: &str,
        horizon_ns: u64,
        price_atoms_per_tick: i64,
    ) -> Result<JointOutcome> {
        let bundle = self.bundle_outcome(
            root,
            std::slice::from_ref(order),
            flow,
            horizon_ns,
            price_atoms_per_tick,
        )?;
        let summary = &bundle.predictions[0];
        Ok(JointOutcome {
            kernel_version: bundle.kernel_version,
            flow: bundle.flow,
            start: bundle.start,
            step_end_times: bundle.step_end_times,
            mark_axis: bundle.mark_axis,
            price_atoms_per_tick,
            order: order.clone(),
            fill_probability: summary.fill_probability,
            fill_and_adverse_probability: summary.fill_and_adverse_probability,
            conditional_markout_ticks: summary.conditional_markout_ticks,
            numerical_error_upper: bundle.numerical_error_upper,
            cells: bundle
                .cells
                .into_iter()
                .map(|c| OutcomeCell {
                    path: c.paths.into_iter().next().expect("one tracked order"),
                    inventory_lots: c.inventory_lots,
                    branch: c.branch,
                })
                .collect(),
        })
    }

    pub fn bundle_outcome(
        &self,
        root: &JointPosterior,
        orders: &[JointOrderBinding],
        flow: &str,
        horizon_ns: u64,
        price_atoms_per_tick: i64,
    ) -> Result<BundleOutcome> {
        let _timer = qvi::profile::stage(qvi::profile::Stage::Forecast);
        self.validate_state(root.time, root)?;
        let tick = price_atoms_per_tick;
        if tick <= 0 || horizon_ns == 0 {
            return Err("invalid order forecast units or horizon".into());
        }
        for (i, order) in orders.iter().enumerate() {
            if ![-1, 1].contains(&order.side)
                || orders[..i].iter().any(|o| o.key == order.key)
                || !root
                    .known_order_keys
                    .iter()
                    .flatten()
                    .chain(
                        root.known_commands
                            .iter()
                            .flat_map(|c| c.target.iter().chain(c.result.iter())),
                    )
                    .any(|o| o == order)
            {
                return Err("forecast order outside the bound action".into());
            }
        }
        let mark_axis = self
            .mark_wealth
            .ok_or("forecast needs the release mark coordinate")?
            .mark_axis;
        let duration = model_time(0, horizon_ns)?;
        let mut groups = BTreeMap::from([(
            vec![OrderPath::default(); orders.len()],
            root.branches.clone(),
        )]);
        let mut elapsed = 0.0;
        let mut step_end_times = Vec::new();
        let mut known = root.clone();
        // Each step's bound is recomputed from the whole current measure
        // (every path group): a hidden activation or fill on the way can
        // raise the hazard without any message.
        while elapsed < duration {
            if step_end_times.len() >= self.propagation.maximum_steps {
                return Err(format!("{}: forecast steps exceed the released step count", qvi::COMPUTE_DEADLINE));
            }
            let current = known.with_branches(groups.values().flatten().cloned().collect::<Vec<JointBranch>>());
            let bound = self.adaptive_step(&current, flow)?;
            let (dt, next_elapsed) = self.mesh_step(root.time, root.time + duration, duration, elapsed, bound)?;
            elapsed = next_elapsed;
            let end = if elapsed == duration { root.time + duration } else { root.time + elapsed };
            step_end_times.push(end);
            // The same uniformized physical row as the filter and first
            // arrival (`Model::accumulate_joint_point_row`): per path group,
            // sum_n Pois(n; Lambda dt) P^n, each jump advancing the order paths.
            let mut starts = Vec::with_capacity(groups.len());
            let mut uniform = 0.0_f64;
            for (path, branches) in groups {
                let endpoint =
                    self.latent_continuous_endpoint(&known.with_branches(branches), flow, end, dt)?;
                let (start, rate, escaped) =
                    self.model.uniformization_start(self.law, &endpoint, flow, dt, false)?;
                if escaped.upper > 0.0 {
                    return Err(qvi::COMPUTE_DEADLINE.into());
                }
                uniform = uniform.max(rate);
                starts.push((path, start));
            }
            let index = step_end_times.len();
            let mut rows = BTreeMap::<Vec<OrderPath>, JointBranchMeasure>::new();
            'restart: for _ in 0..16 {
                rows.clear();
                let mut count = 0usize;
                let mut add = |rows: &mut BTreeMap<Vec<OrderPath>, JointBranchMeasure>,
                               tag: Vec<OrderPath>,
                               branch: JointBranch|
                 -> Result<()> {
                    let measure = rows
                        .entry(tag)
                        .or_insert_with(|| JointBranchMeasure::new(self.law.maximum_branches));
                    let before = measure.len();
                    measure.insert(branch)?;
                    count += measure.len() - before;
                    if count > self.law.maximum_branches {
                        return Err(qvi::COMPUTE_DEADLINE.into());
                    }
                    Ok(())
                };
                if uniform == 0.0 {
                    for (path, start) in &starts {
                        for branch in &start.branches {
                            add(&mut rows, path.clone(), branch.clone())?;
                        }
                    }
                    break 'restart;
                }
                let lambda_dt = positive_product(uniform, dt)?;
                if lambda_dt > 700.0 {
                    return Err(qvi::COMPUTE_DEADLINE.into());
                }
                let mut current: Vec<(Vec<OrderPath>, JointPosterior)> = starts.clone();
                let mut weight = (-lambda_dt).exp();
                let mut cumulative = 0.0_f64;
                let mut n = 0usize;
                loop {
                    for (path, posterior) in &current {
                        for branch in &posterior.branches {
                            let mut term = branch.clone();
                            term.mass = positive_product(term.mass, weight)?;
                            if term.mass > 0.0 {
                                add(&mut rows, path.clone(), term)?;
                            }
                        }
                    }
                    cumulative += weight;
                    if 1.0 - cumulative <= 1e-15 || current.is_empty() {
                        break 'restart;
                    }
                    n += 1;
                    if n > 4 * (lambda_dt.ceil() as usize) + 64 {
                        return Err(qvi::COMPUTE_DEADLINE.into());
                    }
                    let mut next = BTreeMap::<Vec<OrderPath>, JointBranchMeasure>::new();
                    for (path, posterior) in &current {
                        let visited = self.model.visit_joint_point_row_with(
                            self.law, posterior, flow, 1.0 / uniform, dt, end, false,
                            |source, branch| {
                                if branch.pending.len() > self.law.maximum_pending {
                                    return Err(qvi::COMPUTE_DEADLINE.into());
                                }
                                let mut tag = path.clone();
                                for (p, o) in tag.iter_mut().zip(orders) {
                                    p.advance(self.law, &o.key, source, &branch, index)?;
                                }
                                next.entry(tag)
                                    .or_insert_with(|| JointBranchMeasure::new(self.law.maximum_branches))
                                    .insert(branch)
                            },
                        );
                        match visited {
                            Ok(()) => {}
                            Err(reason) if reason == super::UNIFORMIZATION_BELOW_HAZARD => {
                                uniform *= 2.0;
                                continue 'restart;
                            }
                            Err(reason) => return Err(reason),
                        }
                    }
                    current = next
                        .into_iter()
                        .map(|(path, measure)| (path, known.with_branches(measure.into_belief())))
                        .collect();
                    weight *= lambda_dt / n as f64;
                }
            }
            known.time = end;
            self.observation
                .advance_known_clocks(self.model, &mut known, flow, dt)?;
            groups = rows
                .into_iter()
                .map(|(path, rows)| (path, rows.into_belief()))
                .collect();
        }
        let mut cells = Vec::new();
        let mut mass = 0.0;
        let mut moments = vec![crate::joint::adverse_selection::JointFillMoments::default(); orders.len()];
        for (paths, branches) in groups {
            for branch in branches {
                mass += branch.mass;
                let mark = branch.state.coordinates[mark_axis];
                for ((path, order), moment) in paths.iter().zip(orders).zip(&mut moments) {
                    if path.filled_atoms > 0 {
                        let vwap = path.fill_price_times_quantity_atoms as f64
                            / path.filled_atoms as f64 / tick as f64;
                        moment.accumulate(branch.mass, order.side, mark, vwap,
                            root.known_coordinates[mark_axis]);
                    }
                }
                cells.push(BundleCell {
                    paths: paths.clone(),
                    inventory_lots: self.law.catalog[branch.state.mode].inventory_lots,
                    branch,
                });
            }
        }
        if !mass.is_finite() || (mass - 1.0).abs() > 1e-10 {
            return Err("incomplete order forecast mass".into());
        }
        let predictions = moments
            .into_iter()
            .map(|moment| {
                if !moment.signed_markout.is_finite() || !moment.price_change.is_finite() {
                    return Err("invalid conditional price moment".into());
                }
                Ok(ConditionalPrediction {
                    fill_probability: moment.fill_mass / mass,
                    fill_and_adverse_probability: moment.joint_adverse_mass / mass,
                    conditional_markout_ticks: (moment.fill_mass > 0.0)
                        .then(|| moment.signed_markout / moment.fill_mass),
                    conditional_price_change_ticks: (moment.fill_mass > 0.0)
                        .then(|| moment.price_change / moment.fill_mass),
                })
            })
            .collect::<Result<_>>()?;
        Ok(BundleOutcome {
            kernel_version: self.version()?,
            flow: flow.into(),
            start: root.time,
            step_end_times,
            mark_axis,
            price_atoms_per_tick: tick,
            orders: orders.to_vec(),
            predictions,
            cells,
            numerical_error_upper: None,
        })
    }
}

#[cfg(test)]
mod tests;
