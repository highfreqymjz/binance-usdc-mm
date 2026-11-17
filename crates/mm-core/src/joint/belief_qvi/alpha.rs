//! Unnormalized finite split operators, extracted before observation conditioning.
//! This module supplies no continuous density, time interpolation or error proof.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Atom {
    /// Atoms in one group share the original conditional physical branch.
    /// Keeping this grouping preserves its terminal risk predicate.
    group: usize,
    hidden: usize,
    branch: JointBranch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointAlphaChart {
    template: JointPosterior,
    atoms: Vec<Atom>,
}
impl JointAlphaChart {
    pub fn known_mode(&self) -> usize {
        self.template.known_mode
    }
    pub fn time(&self) -> f64 {
        self.template.time
    }
    pub fn basis_len(&self) -> usize {
        self.atoms.len()
    }
}

#[derive(Serialize, Deserialize)]
struct ActionKey {
    id: String,
    duration_bits: u64,
    remaining_bits: u64,
    sequence: Option<u64>,
}

fn strip_audits(p: &mut JointPosterior, prefix: usize) {
    p.consumed.clear();
    p.confirmed_fills.clear();
    p.received_fills.clear();
    p.completed_commands.clear();
    p.confirmed_completions.clear();
    p.known_coordinates[..prefix].fill(0.0);
}
fn branch_key(branch: &JointBranch, prefix: usize, erase_hidden: bool) -> Result<Vec<u8>> {
    let mut b = branch.clone();
    b.mass = 1.0;
    if erase_hidden {
        b.state.coordinates[..prefix].fill(0.0);
        b.theta.masses.fill(0.0);
    }
    serde_json::to_vec(&b).map_err(|e| e.to_string())
}
fn template_key(p: &JointPosterior, prefix: usize) -> Result<Vec<u8>> {
    let mut p = p.clone();
    strip_audits(&mut p, prefix);
    p.branches.clear();
    serde_json::to_vec(&p).map_err(|e| e.to_string())
}

/// Structural dependence proof, including nested non-polynomial fields.
/// Checking sampled beliefs would not establish a reusable linear operator.
fn independent(field: &Affine, prefix: usize) -> bool {
    field.coefficients.iter().take(prefix).all(|x| *x == 0.0)
        && field.nonlinear.iter().all(|n| match n {
            Nonlinear::Product { left, right } => {
                independent(left, prefix) && independent(right, prefix)
            }
            Nonlinear::Quotient {
                numerator,
                denominator,
            } => independent(numerator, prefix) && independent(denominator, prefix),
            Nonlinear::Queue { probability } => {
                probability.age_axes.iter().all(|a| a.axis >= prefix)
            }
            Nonlinear::Hazard {
                age_axis, features, ..
            } => *age_axis >= prefix && features.iter().all(|f| independent(f, prefix)),
            Nonlinear::Exponential { field, .. } | Nonlinear::Logistic { field, .. } => {
                independent(field, prefix)
            }
            Nonlinear::HawkesMark {
                features,
                memory_axes,
                ..
            } => {
                features.iter().all(|f| independent(f, prefix))
                    && memory_axes.iter().flatten().all(|a| *a >= prefix)
            }
        })
}
fn reset_independent(reset: &Reset, prefix: usize, preserve_hidden: bool) -> bool {
    let physical = reset
        .couplings
        .iter()
        .skip(prefix)
        .all(|row| row.iter().take(prefix).all(|v| *v == 0.0));
    physical
        && (!preserve_hidden
            || (0..prefix).all(|axis| {
                reset.scale.get(axis) == Some(&1.0)
                    && reset.shift.get(axis) == Some(&0.0)
                    && reset
                        .couplings
                        .get(axis)
                        .is_none_or(|r| r.iter().all(|v| *v == 0.0))
            }))
}

impl JointKernel<'_> {
    /// Advance the stopped, economically resolved process. This is never a
    /// propagation proof for an ordinary physical no-message interval.
    pub fn alpha_absorbed_chart<F>(
        &self,
        chart: &JointAlphaChart,
        end: f64,
        resolved: F,
    ) -> Result<JointAlphaChart>
    where
        F: Fn(&JointPosterior) -> Result<bool>,
    {
        if !end.is_finite() || end < chart.time() {
            return Err("invalid absorbing alpha clock".into());
        }
        for index in 0..chart.atoms.len() {
            let posterior = self.alpha_atom(chart, index)?;
            if !resolved(&posterior)?
                || self.law.catalog[posterior.known_mode].inventory_lots != 0
                || posterior.known_order_keys.iter().any(Option::is_some)
                || !posterior.known_commands.is_empty()
                || !posterior.terminal_claims.is_empty()
                || posterior.branches.iter().any(|b| {
                    self.law.catalog[b.state.mode].inventory_lots != 0
                        || !b.pending.is_empty()
                        || !b.commands.is_empty()
                        || b.order_keys.iter().any(Option::is_some)
                })
            {
                return Err(
                    "alpha absorption requires resolved flat execution and terminal evidence"
                        .into(),
                );
            }
        }
        let mut next = chart.clone();
        next.template.time = end;
        for branch in next
            .atoms
            .iter_mut()
            .map(|a| &mut a.branch)
            .chain(next.template.branches.iter_mut())
        {
            if let Some(risk) = &mut branch.path_risk {
                if risk.quantity_atoms != 0 {
                    return Err("absorbed risk resource retains inventory".into());
                }
                risk.at_seconds = end;
                risk.validate(
                    self.law
                        .path_risk
                        .as_ref()
                        .ok_or("absorbed risk contract absent")?,
                )?;
            }
        }
        Ok(next)
    }
    fn alpha_domain(&self) -> Result<()> {
        let prefix = self
            .model
            .hidden_states
            .checked_sub(1)
            .ok_or("empty alpha hidden support")?;
        for mode in &self.model.modes {
            if mode
                .terminal
                .iter()
                .chain(mode.resolved_boundary.iter().flatten())
                .any(|f| !independent(f, prefix))
            {
                return Err("alpha operator has posterior-dependent terminal coefficients".into());
            }
            for flow in &mode.flows {
                if flow.scheduled.is_some() {
                    return Err(
                        "alpha finite split does not cover scheduled event decisions".into(),
                    );
                }
                let fields = flow
                    .drift
                    .iter()
                    .chain(&flow.variance)
                    .chain(&flow.wealth_rate)
                    .chain(flow.hidden_rates.iter().flatten())
                    .chain(flow.hidden_wealth.iter().flatten())
                    .chain(flow.factors.iter().map(|f| &f.variance));
                if fields.into_iter().any(|f| !independent(f, prefix)) {
                    return Err("alpha operator has posterior-dependent flow coefficients".into());
                }
                for mark in &flow.observations {
                    if mark
                        .kernel
                        .iter()
                        .flatten()
                        .chain(mark.wealth.iter().flatten())
                        .any(|f| !independent(f, prefix))
                        || !reset_independent(&mark.reset, prefix, false)
                    {
                        return Err("alpha operator has posterior-dependent marked paths".into());
                    }
                }
            }
            for impulse in &mode.interventions {
                if !independent(&impulse.wealth, prefix)
                    || !reset_independent(&impulse.reset, prefix, true)
                {
                    return Err("alpha operator has posterior-dependent intervention paths".into());
                }
            }
        }
        if self
            .law
            .order_price_fields
            .iter()
            .flatten()
            .chain(self.law.command_price_fields.iter().flatten().flatten())
            .any(|field| !independent(field, prefix))
        {
            return Err("alpha operator has posterior-dependent physical price priority".into());
        }
        if self
            .law
            .local_execution
            .iter()
            .any(|binding| !reset_independent(&binding.reset, prefix, true))
        {
            return Err("alpha operator has posterior-dependent local execution reset".into());
        }
        Ok(())
    }

    pub fn alpha_chart(&self, posterior: &JointPosterior) -> Result<(JointAlphaChart, Vec<f64>)> {
        self.alpha_domain()?;
        qvi::SparseInformationModel::validate_state(self, posterior.time, posterior)?;
        let prefix = self.model.hidden_states - 1;
        let mut template = posterior.clone();
        strip_audits(&mut template, prefix);
        template.branches.clear();
        let mut physical_counts = BTreeMap::new();
        for branch in &posterior.branches {
            *physical_counts
                .entry(branch_key(branch, prefix, true)?)
                .or_insert(0usize) += 1;
        }
        let mut groups = BTreeMap::new();
        for branch in &posterior.branches {
            let probabilities = branch.theta.probabilities()?;
            let support: Vec<_> = probabilities
                .iter()
                .enumerate()
                .filter_map(|(i, p)| (*p > 0.0).then_some(i))
                .collect();
            let key = (branch_key(branch, prefix, true)?, support);
            if groups.insert(key, branch).is_some() {
                return Err(
                    "alpha chart requires distinguishable conditional physical groups".into(),
                );
            }
        }
        let mut atoms = Vec::new();
        let mut mass = Vec::new();
        let mut atom_keys = BTreeSet::new();
        for (group, ((physical, _), branch)) in groups.into_iter().enumerate() {
            let probabilities = branch.theta.probabilities()?;
            for (hidden, probability) in probabilities.into_iter().enumerate() {
                if probability == 0.0 && physical_counts[&physical] != 1 {
                    continue;
                }
                let atom = self.model.joint_point(branch, hidden, 1.0)?;
                if !atom_keys.insert(branch_key(&atom, prefix, false)?) {
                    return Err("alpha chart has ambiguous conditional grouping".into());
                }
                atoms.push(Atom {
                    group,
                    hidden,
                    branch: atom,
                });
                mass.push(positive_product(branch.mass, probability)?);
            }
        }
        if atoms.len() > self.law.maximum_branches {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        Ok((JointAlphaChart { template, atoms }, mass))
    }

    pub fn alpha_posterior(&self, chart: &JointAlphaChart, mass: &[f64]) -> Result<JointPosterior> {
        if mass.len() != chart.atoms.len() || mass.iter().any(|m| !m.is_finite() || *m < 0.0) {
            return Err("invalid alpha joint mass".into());
        }
        let total: f64 = mass.iter().sum();
        if !total.is_finite() || total <= 0.0 {
            return Err("alpha posterior requires positive mass".into());
        }
        let mut groups: BTreeMap<usize, (JointBranch, Vec<f64>)> = BTreeMap::new();
        for (atom, mass) in chart.atoms.iter().zip(mass) {
            if *mass == 0.0 {
                continue;
            }
            let entry = groups
                .entry(atom.group)
                .or_insert_with(|| (atom.branch.clone(), vec![0.0; self.model.hidden_states]));
            if branch_key(&entry.0, self.model.hidden_states - 1, true)?
                != branch_key(&atom.branch, self.model.hidden_states - 1, true)?
            {
                return Err("alpha group merges distinct physical states".into());
            }
            entry.1[atom.hidden] += mass;
        }
        let mut p = chart.template.clone();
        p.branches.clear();
        for (mut branch, hidden) in groups.into_values() {
            let sum: f64 = hidden.iter().sum();
            branch.mass = sum / total;
            if branch.mass == 0.0 {
                return Err("alpha group normalization loses positive support".into());
            }
            branch.set_theta(ThetaMeasure::new(hidden)?)?;
            p.branches.push(branch);
        }
        let known = self.model.known_projection(&p)?;
        self.model.set_known_projection(&mut p, &known)?;
        Ok(p)
    }

    pub fn alpha_mass(
        &self,
        chart: &JointAlphaChart,
        posterior: &JointPosterior,
    ) -> Result<Vec<f64>> {
        let prefix = self.model.hidden_states - 1;
        if template_key(&chart.template, prefix)? != template_key(posterior, prefix)? {
            return Err(qvi::OUTSIDE_SUPPORT.into());
        }
        let mut basis = BTreeMap::new();
        for (index, atom) in chart.atoms.iter().enumerate() {
            let key = (atom.hidden, branch_key(&atom.branch, prefix, false)?);
            basis
                .entry(key)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(index));
        }
        let mut mass = vec![0.0; chart.atoms.len()];
        let mut incoming_groups = BTreeSet::new();
        for branch in &posterior.branches {
            let mut input_group = None;
            for (hidden, p) in branch.theta.probabilities()?.into_iter().enumerate() {
                if p == 0.0 {
                    continue;
                }
                let atom = self.model.joint_point(branch, hidden, 1.0)?;
                let key = branch_key(&atom, prefix, false)?;
                let index = basis
                    .get(&(hidden, key))
                    .copied()
                    .flatten()
                    .ok_or(qvi::OUTSIDE_SUPPORT)?;
                let group = chart.atoms[index].group;
                if input_group.is_some_and(|prior| prior != group) {
                    return Err("alpha mass changes conditional physical grouping".into());
                }
                input_group = Some(group);
                mass[index] += positive_product(branch.mass, p)?;
            }
            if let Some(group) = input_group {
                if !incoming_groups.insert(group) {
                    return Err("alpha mass merges distinct conditional physical groups".into());
                }
            }
        }
        self.model.validate_joint(self.law, posterior)?;
        Ok(mass)
    }

    pub fn alpha_subchart(
        &self,
        chart: &JointAlphaChart,
        indices: &[usize],
    ) -> Result<JointAlphaChart> {
        if indices.is_empty() {
            return Err("empty alpha subchart".into());
        }
        let mut seen = BTreeSet::new();
        let atoms = indices
            .iter()
            .map(|index| {
                if !seen.insert(*index) {
                    return Err("duplicate alpha subchart atom".into());
                }
                chart
                    .atoms
                    .get(*index)
                    .cloned()
                    .ok_or_else(|| "alpha subchart index outside basis".into())
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(JointAlphaChart {
            template: chart.template.clone(),
            atoms,
        })
    }

    pub fn alpha_action_id(&self, action_key: &str) -> Result<String> {
        let key: ActionKey = serde_json::from_str(action_key).map_err(|e| e.to_string())?;
        Ok(key.id)
    }
    pub fn alpha_observable_key(&self, chart: &JointAlphaChart) -> Result<Vec<u8>> {
        template_key(&chart.template, self.model.hidden_states - 1)
    }
    pub fn alpha_posterior_observable_key(&self, posterior: &JointPosterior) -> Result<Vec<u8>> {
        template_key(posterior, self.model.hidden_states - 1)
    }

    pub fn alpha_atom(&self, chart: &JointAlphaChart, index: usize) -> Result<JointPosterior> {
        let mut mass = vec![0.0; chart.atoms.len()];
        *mass
            .get_mut(index)
            .ok_or("alpha atom index outside chart")? = 1.0;
        self.alpha_posterior(chart, &mass)
    }

    /// Validate every possibly active physical atom before making any guard
    /// claim. The represented finite certificate concerns exact normalized
    /// binary input masses; it does not repair rounding in branch.mass * p_theta.
    fn finite_guard_support(
        &self,
        time: f64,
        chart: &JointAlphaChart,
        mass: &qvi::cell_enclosure::MassBox,
    ) -> Result<(Vec<usize>, bool, bool)> {
        qvi::AlphaInformationModel::validate_chart(self, time, chart)?;
        self.law.validate(self.model)?;
        mass.validate()?;
        if mass.probabilities.len() != chart.atoms.len() {
            return Err("finite joint guard mass dimension mismatch".into());
        }
        let possible = mass.possible_support()?;
        let mut support = Vec::new();
        let mut fixed = true;
        let mut risk_legal = true;
        let mut groups = BTreeMap::new();
        for (source, (atom, possible)) in chart.atoms.iter().zip(possible).enumerate() {
            if !possible {
                continue;
            }
            support.push(source);
            fixed &= mass.probabilities[source].lower > 0.0;
            let physical = branch_key(&atom.branch, self.model.hidden_states - 1, true)?;
            if let Some(previous) = groups.insert(atom.group, physical.clone()) {
                if previous != physical {
                    return Err("alpha group merges distinct physical states".into());
                }
            }
            // All model/Mark/observation support errors propagate. A resource
            // budget violation is the sole ordinary inadmissibility here.
            risk_legal &= guard_validation(qvi::SparseInformationModel::validate_state(
                self,
                time,
                &self.alpha_row_prior(chart, source),
            ))?;
        }
        Ok((support, fixed, risk_legal))
    }

    fn alpha_row_prior(&self, chart: &JointAlphaChart, source: usize) -> JointPosterior {
        let mut p = chart.template.clone();
        p.branches = vec![chart.atoms[source].branch.clone()];
        p
    }
}

impl JointKernel<'_> {
    fn alpha_outcomes(
        &self,
        chart: &JointAlphaChart,
        duration: f64,
        impulse: bool,
        paths: Vec<(usize, String, JointPosterior)>,
    ) -> Result<Vec<qvi::AlphaOutcome<JointAlphaChart>>> {
        let prefix = self.model.hidden_states - 1;
        let mut observations: BTreeMap<String, Vec<(usize, JointPosterior)>> = BTreeMap::new();
        for (source, observation, posterior) in paths {
            observations
                .entry(observation)
                .or_default()
                .push((source, posterior));
        }
        if observations.len() > self.law.maximum_observations {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        let mut outcomes = Vec::new();
        for (observable_key, rows) in observations {
            let mut template = rows.first().ok_or("empty alpha observation")?.1.clone();
            // The first local receipt ends this outcome before the requested
            // review. Silent quadrature nodes are not observable outcomes.
            let outcome_duration = if template.time == chart.template.time + duration {
                duration
            } else {
                template.time - chart.template.time
            };
            if !outcome_duration.is_finite()
                || outcome_duration < 0.0
                || outcome_duration > duration
                || impulse && outcome_duration != 0.0
                || !impulse && outcome_duration == 0.0
            {
                return Err("alpha first-arrival duration outside requested review".into());
            }
            template.branches.clear();
            strip_audits(&mut template, prefix);
            let known_key = template_key(&template, prefix)?;
            let mut groups: BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, (usize, JointBranch)>> =
                BTreeMap::new();
            let mut raw_entries = Vec::new();
            let mut reward_by_atom = vec![0.0; chart.atoms.len()];
            for (source, posterior) in rows {
                if template_key(&posterior, prefix)? != known_key {
                    return Err(
                        "one alpha observation does not determine a unique known chart".into(),
                    );
                }
                for branch in posterior.branches {
                    for (hidden, probability) in
                        branch.theta.probabilities()?.into_iter().enumerate()
                    {
                        let weight = positive_product(branch.mass, probability)?;
                        if weight == 0.0 {
                            continue;
                        }
                        if !weight.is_finite() || weight < 0.0 {
                            return Err("invalid raw alpha path mass".into());
                        }
                        let atom = self.model.joint_point(&branch, hidden, 1.0)?;
                        let atom_key = branch_key(&atom, prefix, false)?;
                        let group_key = if impulse {
                            serde_json::to_vec(&(
                                chart.atoms[source].group,
                                branch_key(&atom, prefix, true)?,
                            ))
                            .map_err(|e| e.to_string())?
                        } else {
                            atom_key.clone()
                        };
                        groups
                            .entry(group_key.clone())
                            .or_default()
                            .insert(atom_key.clone(), (hidden, atom));
                        reward_by_atom[source] += weight
                            * (branch.accrued_wealth - chart.atoms[source].branch.accrued_wealth);
                        raw_entries.push((source, group_key, atom_key, weight));
                    }
                }
            }
            let mut atoms = Vec::new();
            let mut indices = BTreeMap::new();
            for (group, (group_key, members)) in groups.into_iter().enumerate() {
                for (atom_key, (hidden, branch)) in members {
                    indices.insert((group_key.clone(), atom_key), atoms.len());
                    atoms.push(Atom {
                        group,
                        hidden,
                        branch,
                    });
                }
            }
            if atoms.len() > self.law.maximum_branches {
                return Err(qvi::COMPUTE_DEADLINE.into());
            }
            let mut entries: BTreeMap<(usize, usize), f64> = BTreeMap::new();
            for (source, group, atom, weight) in raw_entries {
                let destination = *indices
                    .get(&(group, atom))
                    .ok_or("alpha destination missing")?;
                *entries.entry((source, destination)).or_default() += weight;
            }
            outcomes.push(qvi::AlphaOutcome {
                observable_key,
                duration: outcome_duration,
                chart: JointAlphaChart { template, atoms },
                entries: entries
                    .into_iter()
                    .map(|((source, destination), weight)| qvi::AlphaEntry {
                        source,
                        destination,
                        weight,
                    })
                    .collect(),
                reward_by_atom,
            });
        }
        Ok(outcomes)
    }
}

impl qvi::AlphaInformationModel for JointKernel<'_> {
    type Chart = JointAlphaChart;
    fn version(&self) -> Result<String> {
        qvi::SparseInformationModel::version(self)
    }
    fn basis_len(&self, chart: &Self::Chart) -> Result<usize> {
        Ok(chart.atoms.len())
    }
    fn validate_chart(&self, time: f64, chart: &Self::Chart) -> Result<()> {
        self.alpha_domain()?;
        if time != chart.time()
            || chart.atoms.is_empty()
            || chart.atoms.len() > self.law.maximum_branches
        {
            return Err("invalid alpha chart clock or capacity".into());
        }
        let mut keys = BTreeSet::new();
        for atom in &chart.atoms {
            if atom.hidden >= self.model.hidden_states
                || atom.branch.mass != 1.0
                || atom.branch.theta.probabilities()?.get(atom.hidden) != Some(&1.0)
                || !keys.insert((
                    atom.group,
                    branch_key(&atom.branch, self.model.hidden_states - 1, false)?,
                ))
            {
                return Err("invalid or duplicate alpha basis atom".into());
            }
        }
        Ok(())
    }
    fn terminal(&self, _time: f64, chart: &Self::Chart) -> Result<qvi::AlphaTerminal> {
        let coefficients = chart
            .atoms
            .iter()
            .map(|a| {
                self.model.modes[a.branch.state.mode].terminal[a.hidden]
                    .at(&a.branch.state.coordinates)
            })
            .collect::<Result<_>>()?;
        Ok(qvi::AlphaTerminal {
            coefficients,
            error_by_atom: None,
        })
    }
    fn finite_mass_enclosure(
        &self,
        time: f64,
        chart: &Self::Chart,
        mass: &[f64],
    ) -> Result<Option<qvi::cell_enclosure::MassBox>> {
        qvi::AlphaInformationModel::validate_chart(self, time, chart)?;
        if mass.len() != chart.atoms.len() {
            return Err("finite joint mass dimension mismatch".into());
        }
        // Scope: the supplied binary numbers themselves, normalized exactly.
        // Upstream branch/probability multiplication has no inferred error bar.
        Ok(Some(qvi::cell_enclosure::normalized_mass_box(mass)?))
    }

    fn finite_admissible(
        &self,
        time: f64,
        chart: &Self::Chart,
        action_key: &str,
        mass: &qvi::cell_enclosure::MassBox,
    ) -> Result<Option<qvi::cell_enclosure::Guard>> {
        use qvi::cell_enclosure::Guard;
        let key: ActionKey = serde_json::from_str(action_key).map_err(|e| e.to_string())?;
        let (support, fixed, risk_legal) = self.finite_guard_support(time, chart, mass)?;
        // Common action/review/sequence predicates depend on the actual
        // positive support. A box touching a support face needs a separate
        // proof over all such faces, never a midpoint legality check.
        let known = self
            .model
            .modes
            .get(chart.known_mode())
            .ok_or(qvi::OUTSIDE_SUPPORT)?;
        let legal = if let Some(sequence) = key.sequence {
            let Some(action) = known.interventions.iter().find(|a| a.id == key.id) else {
                return Ok(Some(Guard::Illegal));
            };
            let mut maximum_sequence = 0;
            let mut common = true;
            for source in &support {
                let prior = self.alpha_row_prior(chart, *source);
                maximum_sequence = maximum_sequence.max(next_planned_sequence(&prior)?);
                if !self.law.command_intervention(chart.known_mode(), &key.id)
                    && !self.model.modes[chart.atoms[*source].branch.state.mode]
                        .interventions
                        .iter()
                        .any(|a| a.id == key.id)
                {
                    common = false;
                    continue;
                }
                // Evaluate the actual reset/wealth/slot/rank/resource contract.
                // Invalid transport and unsupported coefficients are errors,
                // not reasons to remove an otherwise feasible intervention.
                self.model.joint_apply_intervention_with_sequence(
                    self.law,
                    &prior,
                    &key.id,
                    action.reset.mode,
                    sequence,
                )?;
            }
            common && maximum_sequence == sequence
        } else {
            let duration = f64::from_bits(key.duration_bits);
            let remaining = f64::from_bits(key.remaining_bits);
            if !duration.is_finite() || duration <= 0.0 {
                return Err("invalid finite alpha review duration".into());
            }
            let mut review = f64::INFINITY;
            let mut common = known.flows.iter().any(|f| f.id == key.id);
            for source in &support {
                let prior = self.alpha_row_prior(chart, *source);
                // Review time is a strategy opportunity. Hazard positivity
                // controls only the latent internal propagation mesh.
                review = review.min(self.review_duration(&prior, remaining)?);
                common &= self.model.modes[chart.atoms[*source].branch.state.mode]
                    .flows
                    .iter()
                    .any(|f| f.id == key.id);
            }
            common && duration == review
        };
        if !fixed {
            return Ok(None);
        }
        Ok(Some(if legal && risk_legal {
            Guard::MustLegal
        } else {
            Guard::Illegal
        }))
    }

    fn finite_terminal_admissible(
        &self,
        time: f64,
        chart: &Self::Chart,
        mass: &qvi::cell_enclosure::MassBox,
    ) -> Result<Option<qvi::cell_enclosure::Guard>> {
        use qvi::cell_enclosure::{Guard, Interval, mass_box_extrema};
        let (support, fixed, risk_legal) = self.finite_guard_support(time, chart, mass)?;
        if !fixed {
            return Ok(None);
        }
        let prefix = self.model.hidden_states - 1;
        if self.model.risk_budgets.iter().any(|b| {
            b.terminal_loss
                .iter()
                .flatten()
                .any(|loss| !independent(loss, prefix))
        }) {
            // Pure-theta evaluations cannot establish the mixed posterior's
            // risk predicate when its loss coefficients depend on that mixture.
            return Ok(None);
        }
        let mut unresolved = false;
        let mut illegal = !risk_legal;
        let groups: BTreeSet<_> = support.iter().map(|i| chart.atoms[*i].group).collect();
        for group in groups {
            for budget in &self.model.risk_budgets {
                let mut loss_coefficients = vec![Interval::point(0.0); chart.atoms.len()];
                let mut excess_coefficients = loss_coefficients.clone();
                for source in support.iter().filter(|i| chart.atoms[**i].group == group) {
                    let atom = &chart.atoms[*source];
                    let coordinates: Vec<_> = atom
                        .branch
                        .state
                        .coordinates
                        .iter()
                        .copied()
                        .map(Interval::point)
                        .collect();
                    let enclosure::FieldEnclosure::Known(loss) = budget.terminal_loss
                        [atom.branch.state.mode][atom.hidden]
                        .enclose(&coordinates)?
                    else {
                        return Ok(None);
                    };
                    let resource = atom.branch.state.coordinates[budget.axis];
                    loss_coefficients[*source] = loss;
                    excess_coefficients[*source] = loss.sub(Interval::point(resource))?;
                }
                // Do not normalize each theta atom or pool distinct physical
                // groups. Positive group mass permits multiplying the exact
                // conditional expectation inequality by that same group mass.
                let loss = mass_box_extrema(mass, &loss_coefficients)?;
                let excess = mass_box_extrema(mass, &excess_coefficients)?;
                if loss.upper < 0.0 {
                    return Err("invalid terminal risk loss".into());
                }
                if loss.lower < 0.0 {
                    unresolved = true;
                }
                if excess.lower > 0.0 {
                    illegal = true;
                } else if excess.upper > 0.0 {
                    unresolved = true;
                }
            }
        }
        Ok(if illegal {
            Some(Guard::Illegal)
        } else if unresolved {
            None
        } else {
            Some(Guard::MustLegal)
        })
    }

    fn terminal_admissible(&self, time: f64, chart: &Self::Chart, mass: &[f64]) -> Result<bool> {
        let posterior = self.alpha_posterior(chart, mass)?;
        if !guard_validation(qvi::SparseInformationModel::validate_state(
            self, time, &posterior,
        ))? {
            return Ok(false);
        }
        for branch in &posterior.branches {
            if !self.model.joint_viable(branch, true)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn intervention_rank(&self, chart: &Self::Chart) -> Result<u64> {
        chart
            .atoms
            .iter()
            .map(|a| self.model.intervention_rank(&a.branch.state))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .max()
            .ok_or_else(|| "empty alpha rank support".into())
    }
    fn admissible(
        &self,
        time: f64,
        chart: &Self::Chart,
        action_key: &str,
        mass: &[f64],
    ) -> Result<bool> {
        let key: ActionKey = serde_json::from_str(action_key).map_err(|e| e.to_string())?;
        let posterior = self.alpha_posterior(chart, mass)?;
        if !guard_validation(qvi::SparseInformationModel::validate_state(
            self, time, &posterior,
        ))? {
            return Ok(false);
        }
        if let Some(sequence) = key.sequence {
            if next_planned_sequence(&posterior)? != sequence {
                return Ok(false);
            }
            let Some(action) = self.model.modes[posterior.known_mode]
                .interventions
                .iter()
                .find(|a| a.id == key.id)
            else {
                return Ok(false);
            };
            if !self.law.command_intervention(posterior.known_mode, &key.id)
                && !posterior.branches.iter().all(|b| {
                    self.model.modes[b.state.mode]
                        .interventions
                        .iter()
                        .any(|a| a.id == key.id)
                })
            {
                return Ok(false);
            }
            self.model.joint_apply_intervention(
                self.law,
                &posterior,
                &key.id,
                action.reset.mode,
            )?;
            return Ok(true);
        }
        let duration = f64::from_bits(key.duration_bits);
        if !posterior.branches.iter().all(|b| {
            self.model.modes[b.state.mode]
                .flows
                .iter()
                .any(|f| f.id == key.id)
        }) {
            return Ok(false);
        }
        Ok(self.review_duration(&posterior, f64::from_bits(key.remaining_bits))? == duration)
    }
    fn actions(
        &self,
        time: f64,
        remaining: f64,
        chart: &Self::Chart,
    ) -> Result<Vec<qvi::AlphaAction<Self::Chart>>> {
        qvi::AlphaInformationModel::validate_chart(self, time, chart)?;
        let known = self
            .model
            .modes
            .get(chart.known_mode())
            .ok_or(qvi::OUTSIDE_SUPPORT)?;
        let mut durations = BTreeSet::new();
        let mut row_duration = Vec::new();
        for source in 0..chart.atoms.len() {
            let duration = self.review_duration(&self.alpha_row_prior(chart, source), remaining)?;
            durations.insert(duration.to_bits());
            row_duration.push(duration);
        }
        let mut actions = Vec::new();
        for flow in &known.flows {
            for duration_bits in &durations {
                let duration = f64::from_bits(*duration_bits);
                let source_legal: Vec<_> = chart
                    .atoms
                    .iter()
                    .enumerate()
                    .map(|(i, a)| {
                        self.model.modes[a.branch.state.mode]
                            .flows
                            .iter()
                            .any(|f| f.id == flow.id)
                            && duration <= row_duration[i]
                    })
                    .collect();
                if !source_legal.iter().any(|legal| *legal) {
                    continue;
                }
                // Freeze one quadrature mesh on the whole released chart
                // support before extracting any pure-theta row. A row-specific
                // adaptive timestamp would falsely reveal its hidden source.
                // Include every legal atom, irrespective of its current mass.
                let mut mesh_prior = chart.template.clone();
                mesh_prior.branches = chart
                    .atoms
                    .iter()
                    .enumerate()
                    .filter(|(source, _)| source_legal[*source])
                    .map(|(_, atom)| {
                        let mut branch = atom.branch.clone();
                        branch.mass = 1.0;
                        branch
                    })
                    .collect();
                normalize_joint(&mut mesh_prior)?;
                let mesh = self.first_arrival_mesh(&mesh_prior, &flow.id, duration)?;
                let mut paths = Vec::new();
                for (source, legal) in source_legal.iter().enumerate() {
                    if !legal {
                        continue;
                    }
                    let prior = self.alpha_row_prior(chart, source);
                    for (key, posterior) in
                        self.wait_action_raw_on_mesh(&prior, &flow.id, duration, &mesh)?
                    {
                        paths.push((source, key, posterior));
                    }
                }
                let key = serde_json::to_string(&ActionKey {
                    id: flow.id.clone(),
                    duration_bits: *duration_bits,
                    remaining_bits: remaining.to_bits(),
                    sequence: None,
                })
                .map_err(|e| e.to_string())?;
                actions.push(qvi::AlphaAction {
                    key,
                    id: flow.id.clone(),
                    source_legal,
                    outcomes: self.alpha_outcomes(chart, duration, false, paths)?,
                    reward_by_atom: vec![0.0; chart.atoms.len()],
                    local_error_by_atom: None,
                });
            }
        }
        let sequences = (0..chart.atoms.len())
            .map(|i| next_planned_sequence(&self.alpha_row_prior(chart, i)))
            .collect::<Result<BTreeSet<_>>>()?;
        for impulse in &known.interventions {
            for sequence in &sequences {
                let mut source_legal = Vec::new();
                let mut paths = Vec::new();
                for (source, atom) in chart.atoms.iter().enumerate() {
                    let prior = self.alpha_row_prior(chart, source);
                    let legal = (self
                        .law
                        .command_intervention(chart.known_mode(), &impulse.id)
                        || self.model.modes[atom.branch.state.mode]
                            .interventions
                            .iter()
                            .any(|a| a.id == impulse.id))
                        && next_planned_sequence(&prior)? <= *sequence;
                    source_legal.push(legal);
                    if !legal {
                        continue;
                    }
                    let posterior = self.model.joint_apply_intervention_with_sequence(
                        self.law,
                        &prior,
                        &impulse.id,
                        impulse.reset.mode,
                        *sequence,
                    )?;
                    paths.push((source, "intervention".into(), posterior));
                }
                if !source_legal.iter().any(|legal| *legal) {
                    continue;
                }
                let key = serde_json::to_string(&ActionKey {
                    id: impulse.id.clone(),
                    duration_bits: 0.0f64.to_bits(),
                    remaining_bits: remaining.to_bits(),
                    sequence: Some(*sequence),
                })
                .map_err(|e| e.to_string())?;
                actions.push(qvi::AlphaAction {
                    key,
                    id: impulse.id.clone(),
                    source_legal,
                    outcomes: self.alpha_outcomes(chart, 0.0, true, paths)?,
                    reward_by_atom: vec![0.0; chart.atoms.len()],
                    local_error_by_atom: None,
                });
            }
        }
        Ok(actions)
    }
}

fn guard_validation(result: Result<()>) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        // validate_state checks joint structure and the posterior simplex before
        // issuing this error for an actual resource-budget violation. A generic
        // OUTSIDE_SUPPORT (for example nonpositive Mark) is missing operator
        // support, not evidence that removing the action is valid.
        Err(e) if e == qvi::RISK_OUTSIDE_SUPPORT => Ok(false),
        Err(e) => Err(e),
    }
}
