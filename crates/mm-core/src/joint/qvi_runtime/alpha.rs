//! Reusable joint-belief policy families with the same absolute T and disposal g.
use super::*;
use crate::joint::belief_qvi::JointAlphaChart;
use crate::joint::qvi::AlphaInformationModel;

#[derive(Clone, Copy)]
enum Scope<'a> {
    Full,
    Restricted,
    Gated {
        full: &'a qvi::AlphaFamily<JointAlphaChart>,
        full_index: &'a qvi::SparseIndex,
        restricted: &'a qvi::AlphaFamily<JointAlphaChart>,
        restricted_index: &'a qvi::SparseIndex,
    },
}

struct Policy<'a> {
    artifact: &'a Artifact,
    runtime: &'a JointRuntime,
    scope: Scope<'a>,
    contract: &'a str,
    tails: &'a JointTailValues<'a>,
}

impl Policy<'_> {
    fn kernel(&self) -> JointKernel<'_> {
        self.artifact.joint_kernel(self.runtime)
    }
    fn exit(&self) -> Result<JointExitPolicy<'_>> {
        Ok(JointExitPolicy {
            kernel: self.kernel(),
            artifact: self.artifact,
            contract: self
                .runtime
                .exit
                .as_ref()
                .ok_or("joint exit contract missing")?,
            tails: Some(self.tails),
        })
    }
    fn budget(&self) -> Result<usize> {
        let options = self.options()?;
        options
            .maximum_states
            .checked_mul(options.maximum_outcomes)
            .ok_or_else(|| qvi::COMPUTE_DEADLINE.into())
    }
    fn options(&self) -> Result<qvi::SparseOptions> {
        let exit = &self
            .runtime
            .exit
            .as_ref()
            .ok_or("joint exit contract missing")?
            .options;
        let business = &self.runtime.options;
        Ok(qvi::SparseOptions {
            end: exit.end,
            maximum_states: business
                .maximum_states
                .checked_add(exit.maximum_states)
                .ok_or(qvi::COMPUTE_DEADLINE)?,
            maximum_actions: business.maximum_actions.max(exit.maximum_actions),
            maximum_outcomes: business.maximum_outcomes.max(exit.maximum_outcomes),
            maximum_depth: business
                .maximum_depth
                .checked_add(exit.maximum_depth)
                .ok_or(qvi::COMPUTE_DEADLINE)?,
        })
    }
}

/// A nonempty support shared by every normalized mass in the box.
/// The representative is used only for predicates already proved structural;
/// it is never a sample-based certificate for a numerical risk threshold.
fn fixed_support_mass(mass: &qvi::cell_enclosure::MassBox) -> Result<Option<Vec<f64>>> {
    mass.validate()?;
    if mass
        .probabilities
        .iter()
        .any(|p| p.lower == 0.0 && p.upper > 0.0)
    {
        return Ok(None);
    }
    Ok(Some(mass.probabilities.iter().map(|p| p.lower).collect()))
}

impl AlphaInformationModel for Policy<'_> {
    type Chart = JointAlphaChart;
    fn version(&self) -> Result<String> {
        controller::fingerprint(&(
            self.contract,
            match self.scope {
                Scope::Full => "full",
                Scope::Restricted => "restricted",
                Scope::Gated { .. } => "gated",
            },
        ))
    }
    fn chart_key(&self, time: f64, chart: &Self::Chart) -> Result<ExitKey> {
        AlphaInformationModel::chart_key(&self.kernel(), time, chart)
    }
    fn basis_len(&self, chart: &Self::Chart) -> Result<usize> {
        Ok(chart.basis_len())
    }
    fn validate_chart(&self, time: f64, chart: &Self::Chart) -> Result<()> {
        AlphaInformationModel::validate_chart(&self.kernel(), time, chart)
    }
    fn intervention_rank(&self, chart: &Self::Chart) -> Result<u64> {
        AlphaInformationModel::intervention_rank(&self.kernel(), chart)
    }
    fn terminal(&self, time: f64, chart: &Self::Chart) -> Result<qvi::AlphaTerminal> {
        let exit = self.exit()?;
        let mut coefficients = Vec::with_capacity(chart.basis_len());
        let mut errors = Some(Vec::with_capacity(chart.basis_len()));
        for i in 0..chart.basis_len() {
            let atom = self.kernel().alpha_atom(chart, i)?;
            let terminal = SparseInformationModel::terminal(&exit, time, &atom)?;
            coefficients.push(terminal.value);
            match (errors.as_mut(), terminal.error) {
                (Some(errors), Some(error)) => errors.push(error),
                _ => errors = None,
            }
        }
        Ok(qvi::AlphaTerminal {
            coefficients,
            error_by_atom: errors,
        })
    }
    fn terminal_admissible(&self, _time: f64, chart: &Self::Chart, mass: &[f64]) -> Result<bool> {
        let posterior = self.kernel().alpha_posterior(chart, mass)?;
        let exit = self.exit()?;
        if exit.resolved(&posterior)? {
            return Ok(true);
        }
        // The existing absorbing-chain proof is fully observed and stationary.
        // Atomwise values cannot silently extend that proof to a hidden mixture.
        exit.validate_tail_scope()?;
        exit.tail_state(&posterior)?;
        Ok(true)
    }
    fn finite_mass_enclosure(
        &self,
        time: f64,
        chart: &Self::Chart,
        mass: &[f64],
    ) -> Result<Option<qvi::cell_enclosure::MassBox>> {
        AlphaInformationModel::finite_mass_enclosure(&self.kernel(), time, chart, mass)
    }
    fn finite_terminal_admissible(
        &self,
        time: f64,
        chart: &Self::Chart,
        mass: &qvi::cell_enclosure::MassBox,
    ) -> Result<Option<qvi::cell_enclosure::Guard>> {
        use qvi::cell_enclosure::Guard;
        let Some(representative) = fixed_support_mass(mass)? else {
            return Ok(None);
        };
        let kernel = self.kernel();
        let exit = self.exit()?;
        let mut all_resolved = true;
        let mut active = 0;
        for (i, value) in representative.iter().enumerate() {
            if *value > 0.0 {
                active += 1;
                all_resolved &= exit.resolved(&kernel.alpha_atom(chart, i)?)?;
            }
        }
        if all_resolved {
            return Ok(Some(Guard::MustLegal));
        }
        // The stationary tail contract only admits one fully observed
        // physical atom. Do not extend it by averaging hidden exit states.
        if active != 1 {
            return Ok(None);
        }
        self.terminal_admissible(time, chart, &representative)
            .map(|yes| {
                Some(if yes {
                    Guard::MustLegal
                } else {
                    Guard::Illegal
                })
            })
    }
    fn finite_admissible(
        &self,
        time: f64,
        chart: &Self::Chart,
        action_key: &str,
        mass: &qvi::cell_enclosure::MassBox,
    ) -> Result<Option<qvi::cell_enclosure::Guard>> {
        use qvi::cell_enclosure::Guard;
        let kernel = self.kernel();
        if time >= self.runtime.options.end {
            let Some(representative) = fixed_support_mass(mass)? else {
                return Ok(None);
            };
            let posterior = kernel.alpha_posterior(chart, &representative)?;
            let exit = self.exit()?;
            // Resolution depends on physical position/pending claims, not on
            // relative positive masses. The fixed-support proof preserves it.
            let resolved = exit.resolved(&posterior)?;
            if action_key == "resolved-disposal" {
                return Ok(Some(if resolved {
                    Guard::MustLegal
                } else {
                    Guard::Illegal
                }));
            }
            let rule = exit
                .contract
                .rules
                .iter()
                .find(|rule| rule.mode == chart.known_mode())
                .ok_or("fixed exit policy lacks the observed execution mode")?;
            if resolved || kernel.alpha_action_id(action_key)? != rule.action_id {
                return Ok(Some(Guard::Illegal));
            }
            // This check is branchwise in physical inventory and submitted
            // commands; the representative includes the complete fixed support.
            exit.check_action(&posterior, &rule.action_id)?;
            return AlphaInformationModel::finite_admissible(
                &kernel, time, chart, action_key, mass,
            );
        }
        let id = kernel.alpha_action_id(action_key)?;
        if self.artifact.adds_risk_offline(chart.known_mode(), &id)? {
            match self.scope {
                Scope::Restricted => return Ok(Some(Guard::Illegal)),
                // Evidence gating is a separate policy restriction. There is
                // no whole-box economic-advantage proof supplied here.
                Scope::Gated { .. } => return Ok(None),
                Scope::Full => {}
            }
        }
        AlphaInformationModel::finite_admissible(&kernel, time, chart, action_key, mass)
    }
    fn actions(
        &self,
        time: f64,
        remaining: f64,
        chart: &Self::Chart,
    ) -> Result<Vec<qvi::AlphaAction<Self::Chart>>> {
        if time < self.runtime.options.end {
            return AlphaInformationModel::actions(
                &self.kernel(),
                time,
                remaining.min(self.runtime.options.end - time),
                chart,
            );
        }
        let exit = self.exit()?;
        let kernel = self.kernel();
        let resolved: Vec<_> = (0..chart.basis_len())
            .map(|i| exit.resolved(&kernel.alpha_atom(chart, i)?))
            .collect::<Result<_>>()?;
        let indices: Vec<_> = resolved
            .iter()
            .enumerate()
            .filter_map(|(i, yes)| yes.then_some(i))
            .collect();
        let mut actions = Vec::new();
        if !indices.is_empty() {
            let subchart = kernel.alpha_subchart(chart, &indices)?;
            let destination =
                kernel.alpha_absorbed_chart(&subchart, time + remaining, |posterior| {
                    exit.resolved(posterior)
                })?;
            actions.push(qvi::AlphaAction {
                key: "resolved-disposal".into(),
                id: "resolved-disposal".into(),
                source_legal: resolved.clone(),
                reward_by_atom: vec![0.0; chart.basis_len()],
                local_error_by_atom: Some(vec![0.0; chart.basis_len()]),
                outcomes: vec![qvi::AlphaOutcome {
                    observable_key: "resolved-disposal".into(),
                    duration: remaining,
                    chart: destination,
                    entries: indices
                        .iter()
                        .enumerate()
                        .map(|(destination, source)| qvi::AlphaEntry {
                            source: *source,
                            destination,
                            weight: 1.0,
                        })
                        .collect(),
                    reward_by_atom: vec![0.0; chart.basis_len()],
                }],
            });
        }
        if resolved.iter().any(|yes| !yes) {
            let rule = exit
                .contract
                .rules
                .iter()
                .find(|r| r.mode == chart.known_mode())
                .ok_or("fixed exit policy lacks the observed execution mode")?;
            // Retain every support/duration variant of the prescribed action.
            actions.extend(
                AlphaInformationModel::actions(&kernel, time, remaining, chart)?
                    .into_iter()
                    .filter(|action| action.id == rule.action_id),
            );
        }
        Ok(actions)
    }

    fn admissible(
        &self,
        time: f64,
        chart: &Self::Chart,
        action_key: &str,
        mass: &[f64],
    ) -> Result<bool> {
        let kernel = self.kernel();
        let posterior = kernel.alpha_posterior(chart, mass)?;
        if time >= self.runtime.options.end {
            let exit = self.exit()?;
            if action_key == "resolved-disposal" {
                return exit.resolved(&posterior);
            }
            let rule = exit
                .contract
                .rules
                .iter()
                .find(|r| r.mode == chart.known_mode())
                .ok_or("fixed exit policy lacks the observed execution mode")?;
            if exit.resolved(&posterior)? || kernel.alpha_action_id(action_key)? != rule.action_id {
                return Ok(false);
            }
            exit.check_action(&posterior, &rule.action_id)?;
            return AlphaInformationModel::admissible(&kernel, time, chart, action_key, mass);
        }
        if !AlphaInformationModel::admissible(&kernel, time, chart, action_key, mass)? {
            return Ok(false);
        }
        let action_id = kernel.alpha_action_id(action_key)?;
        if !self
            .artifact
            .adds_risk_offline(chart.known_mode(), &action_id)?
        {
            return Ok(true);
        }
        match self.scope {
            Scope::Full => Ok(true),
            Scope::Restricted => Ok(false),
            Scope::Gated {
                full,
                full_index,
                restricted,
                restricted_index,
            } => {
                let key = self.chart_key(time, chart)?;
                let full_policy = Self {
                    scope: Scope::Full,
                    ..*self
                };
                let safe_policy = Self {
                    scope: Scope::Restricted,
                    ..*self
                };
                let full = qvi::evaluate_alpha_family(
                    &full_policy,
                    full,
                    *full_index.get(&key).ok_or(qvi::OUTSIDE_SUPPORT)?,
                    mass,
                    self.budget()?,
                )?;
                let safe = qvi::evaluate_alpha_family(
                    &safe_policy,
                    restricted,
                    *restricted_index.get(&key).ok_or(qvi::OUTSIDE_SUPPORT)?,
                    mass,
                    self.budget()?,
                )?;
                Ok(full
                    .as_ref()
                    .and_then(|v| v.actions.iter().find(|a| a.key == action_key))
                    .and_then(|a| a.lower)
                    .zip(safe.as_ref().and_then(|v| v.upper))
                    .is_some_and(|(lower, upper)| lower > upper))
            }
        }
    }
}

#[cfg(feature = "offline-model-tools")]
pub(super) fn compile(
    artifact: &Artifact,
    time: f64,
    posterior: &JointPosterior,
) -> Result<JointContinuation> {
    let runtime = artifact.joint.as_ref().ok_or("joint runtime missing")?;
    artifact.validate_joint_exit_contract(runtime)?;
    let tail_cache = std::cell::RefCell::new(ExitTailSolutions::new());
    let tails = JointTailValues::Build(&tail_cache);
    let identity = artifact.joint_contract_hash(runtime)?;
    let policy = Policy {
        artifact,
        runtime,
        scope: Scope::Full,
        contract: &identity,
        tails: &tails,
    };
    let (chart, _) = policy.kernel().alpha_chart(posterior)?;
    let options = policy.options()?;
    let full = qvi::compile_alpha_family(&policy, time, &chart, &options)?;
    let seeds: Vec<_> = full
        .nodes()
        .iter()
        .map(|node| (node.time, node.chart.clone()))
        .collect();
    let restricted_policy = Policy {
        scope: Scope::Restricted,
        ..policy
    };
    let restricted = qvi::compile_alpha_domain(&restricted_policy, &seeds, &options)?;
    let full_index = qvi::alpha_family_index(&policy, &full)?;
    let restricted_index = qvi::alpha_family_index(&restricted_policy, &restricted)?;
    let gated_policy = Policy {
        scope: Scope::Gated {
            full: &full,
            full_index: &full_index,
            restricted: &restricted,
            restricted_index: &restricted_index,
        },
        ..policy
    };
    let gated = qvi::compile_alpha_domain(&gated_policy, &seeds, &options)?;
    Ok(JointContinuation {
        algorithm: JOINT_CONTINUATION_ALGORITHM.into(),
        contract_sha256: artifact.joint_contract_hash(runtime)?,
        initial: posterior.clone(),
        full,
        restricted,
        gated,
        exit_tail_solutions: tail_cache.into_inner().into_values().collect(),
    })
}

pub(super) fn validate(artifact: &Artifact) -> Result<&JointContinuationIndex> {
    let runtime = artifact.joint.as_ref().ok_or("joint runtime missing")?;
    let continuation = runtime.continuation.as_ref().ok_or(qvi::OUTSIDE_SUPPORT)?;
    if continuation.algorithm != JOINT_CONTINUATION_ALGORITHM
        || continuation.contract_sha256 != artifact.joint_contract_hash(runtime)?
        || continuation.full.start() != continuation.initial.time
        || continuation.full.start() != continuation.restricted.start()
        || continuation.full.start() != continuation.gated.start()
    {
        return Err("joint continuation algorithm, M, T/g or support contract mismatch".into());
    }
    let contract = artifact.validate_joint_exit_contract(runtime)?;
    let exit = JointExitPolicy {
        kernel: artifact.joint_kernel(runtime),
        artifact,
        contract,
        tails: None,
    };
    let mut tail_values = std::collections::BTreeMap::new();
    let mut count = 0_usize;
    for solution in &continuation.exit_tail_solutions {
        count = count
            .checked_add(solution.states.len())
            .ok_or(qvi::COMPUTE_DEADLINE)?;
        if count > exit.tail_contract()?.maximum_states {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        let (key, terminal) = exit.validate_tail(solution)?;
        if tail_values.insert(key, terminal).is_some() {
            return Err("duplicate exit tail root".into());
        }
    }
    let tails = JointTailValues::Verified(&tail_values);
    let identity = artifact.joint_contract_hash(runtime)?;
    let policy = Policy {
        artifact,
        runtime,
        scope: Scope::Full,
        contract: &identity,
        tails: &tails,
    };
    let options = policy.options()?;
    qvi::validate_alpha_family(&policy, &continuation.full, &options)?;
    let full = qvi::alpha_family_index(&policy, &continuation.full)?;
    let restricted_policy = Policy {
        scope: Scope::Restricted,
        ..policy
    };
    qvi::validate_alpha_family(&restricted_policy, &continuation.restricted, &options)?;
    let restricted = qvi::alpha_family_index(&restricted_policy, &continuation.restricted)?;
    let gated_policy = Policy {
        scope: Scope::Gated {
            full: &continuation.full,
            full_index: &full,
            restricted: &continuation.restricted,
            restricted_index: &restricted,
        },
        ..policy
    };
    qvi::validate_alpha_family(&gated_policy, &continuation.gated, &options)?;
    let gated = qvi::alpha_family_index(&gated_policy, &continuation.gated)?;
    if full.keys().ne(restricted.keys()) || full.keys().ne(gated.keys()) {
        return Err("joint policy families have different chart support".into());
    }
    let mut required_tails = std::collections::BTreeSet::new();
    let mut observable = std::collections::BTreeMap::<ExitKey, Vec<usize>>::new();
    let kernel = policy.kernel();
    for (i, node) in continuation.full.nodes().iter().enumerate() {
        observable
            .entry((
                node.time.to_bits(),
                kernel.alpha_observable_key(&node.chart)?,
            ))
            .or_default()
            .push(i);
        if node.time == contract.dispose_until {
            for atom in 0..node.basis_len {
                let posterior = kernel.alpha_atom(&node.chart, atom)?;
                if !exit.resolved(&posterior)? {
                    required_tails.insert(SparseInformationModel::state_key(
                        &kernel,
                        0.0,
                        &exit.tail_state(&posterior)?,
                    )?);
                }
            }
        }
    }
    if required_tails.iter().ne(tail_values.keys()) {
        return Err("exit tail support differs from unresolved disposal charts".into());
    }
    let (seed_chart, seed_mass) = kernel.alpha_chart(&continuation.initial)?;
    let root = continuation
        .full
        .nodes()
        .get(continuation.full.root())
        .ok_or("joint continuation root missing")?;
    if policy.chart_key(root.time, &root.chart)?
        != policy.chart_key(continuation.initial.time, &seed_chart)?
        || seed_mass.is_empty()
    {
        return Err("joint continuation changes causal initial support".into());
    }
    let terminal_errors_complete = continuation
        .full
        .nodes()
        .iter()
        .filter_map(|n| n.terminal.as_ref())
        .all(|t| t.error_by_atom.is_some());
    let index = JointContinuationIndex {
        full,
        restricted,
        gated,
        observable,
        tail_values,
        // Operator coefficients are verified. A complete error propagation
        // proof across dynamic guards is still a separate required certificate.
        finite_operator_errors_complete: false,
        terminal_errors_complete,
        hash: controller::fingerprint(continuation)?,
    };
    if let Some(existing) = artifact.joint_index_cache.get() {
        if existing.hash != index.hash {
            return Err("immutable joint continuation changed after validation".into());
        }
        return Ok(existing);
    }
    Ok(artifact.joint_index_cache.get_or_init(|| index))
}

pub(super) fn locate(
    artifact: &Artifact,
    runtime: &JointRuntime,
    continuation: &JointContinuation,
    index: &JointContinuationIndex,
    posterior: &JointPosterior,
) -> Result<(usize, Vec<f64>)> {
    let kernel = artifact.joint_kernel(runtime);
    let key = (
        posterior.time.to_bits(),
        kernel.alpha_posterior_observable_key(posterior)?,
    );
    let candidates = index.observable.get(&key).ok_or(qvi::OUTSIDE_SUPPORT)?;
    for candidate in candidates {
        let node = &continuation.full.nodes()[*candidate];
        if let Ok(mass) = kernel.alpha_mass(&node.chart, posterior) {
            return Ok((*candidate, mass));
        }
    }
    Err(qvi::OUTSIDE_SUPPORT.into())
}

pub(super) fn evaluate(
    artifact: &Artifact,
    runtime: &JointRuntime,
    continuation: &JointContinuation,
    index: &JointContinuationIndex,
    posterior: &JointPosterior,
) -> Result<(
    qvi::AlphaEvaluation,
    qvi::AlphaEvaluation,
    qvi::AlphaEvaluation,
)> {
    let (node, mass) = locate(artifact, runtime, continuation, index, posterior)?;
    let tails = JointTailValues::Verified(&index.tail_values);
    let identity = artifact.joint_contract_hash(runtime)?;
    let policy = Policy {
        artifact,
        runtime,
        scope: Scope::Full,
        contract: &identity,
        tails: &tails,
    };
    let key = policy.chart_key(posterior.time, &continuation.full.nodes()[node].chart)?;
    let budget = policy.budget()?;
    let full = qvi::evaluate_alpha_family(&policy, &continuation.full, node, &mass, budget)?
        .ok_or("no full joint policy at current posterior")?;
    let restricted = qvi::evaluate_alpha_family(
        &Policy {
            scope: Scope::Restricted,
            ..policy
        },
        &continuation.restricted,
        *index.restricted.get(&key).ok_or(qvi::OUTSIDE_SUPPORT)?,
        &mass,
        budget,
    )?
    .ok_or("no restricted joint policy at current posterior")?;
    let gated = qvi::evaluate_alpha_family(
        &Policy {
            scope: Scope::Gated {
                full: &continuation.full,
                full_index: &index.full,
                restricted: &continuation.restricted,
                restricted_index: &index.restricted,
            },
            ..policy
        },
        &continuation.gated,
        *index.gated.get(&key).ok_or(qvi::OUTSIDE_SUPPORT)?,
        &mass,
        budget,
    )?
    .ok_or("no gated joint policy at current posterior")?;
    Ok((full, restricted, gated))
}
