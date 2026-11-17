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
    pub fn with_time(&self, time: f64) -> Result<Self> {
        if !time.is_finite() || time < self.template.time {
            return Err("invalid alpha chart time advance".into());
        }
        let mut chart = self.clone();
        chart.template.time = time;
        Ok(chart)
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
            let probabilities = self.model.probabilities(&branch.state)?;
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
            let probabilities = self.model.probabilities(&branch.state)?;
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
                mass.push(branch.mass * probability);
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
            store_posterior(&mut branch.state, &hidden)?;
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
            for (hidden, p) in self
                .model
                .probabilities(&branch.state)?
                .into_iter()
                .enumerate()
            {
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
                mass[index] += branch.mass * p;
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
                    for (hidden, probability) in self
                        .model
                        .probabilities(&branch.state)?
                        .into_iter()
                        .enumerate()
                    {
                        let weight = branch.mass * probability;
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
                duration,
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
                || self
                    .model
                    .probabilities(&atom.branch.state)?
                    .get(atom.hidden)
                    != Some(&1.0)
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
    fn terminal_admissible(&self, time: f64, chart: &Self::Chart, mass: &[f64]) -> Result<bool> {
        let posterior = self.alpha_posterior(chart, mass)?;
        if !guard_validation(qvi::SparseInformationModel::validate_state(
            self, time, &posterior,
        ))? {
            return Ok(false);
        }
        for branch in &posterior.branches {
            if !self.model.viable(time, &branch.state, true)? {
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
            if !posterior.branches.iter().all(|b| {
                self.model.modes[b.state.mode]
                    .interventions
                    .iter()
                    .any(|a| a.id == key.id)
            }) {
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
                let mut paths = Vec::new();
                for (source, legal) in source_legal.iter().enumerate() {
                    if !legal {
                        continue;
                    }
                    let prior = self.alpha_row_prior(chart, source);
                    for (key, posterior) in self.wait_action_raw(&prior, &flow.id, duration)? {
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
                    let legal = self.model.modes[atom.branch.state.mode]
                        .interventions
                        .iter()
                        .any(|a| a.id == impulse.id)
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
