//! Exhaustive exact-integer candidate compilation against authoritative core
//! rules/FSM/resource state. A finite search boundary is explicit, never called
//! the physical maximum or inferred from the largest historical fill.
use crate::{
    Result,
    engine::{CommandStatus, State},
    joint::{control::Plan, mpc::Domain},
};
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub plan: Plan,
    pub resulting_mode_signature: String,
    pub prepared_commands: usize,
    pub waiting_commands: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainReport {
    pub core_sequence: u64,
    pub rules_version: u64,
    pub candidates: Vec<Candidate>,
    /// Canonical integer points actually compiled after exact venue filtering.
    /// Keep/Cancel each count once, independent of irrelevant price/lot axes.
    pub visited_integer_points: usize,
    pub rejected: Vec<(String, String)>,
    pub scope_hash: String,
}
pub fn compile(
    state: &State,
    domain: &Domain,
    now_ns: u64,
    expires_ns: u64,
    maximum_points: usize,
) -> Result<DomainReport> {
    if domain.rules.version != state.config.contract.identity.rules_version
        || domain.rules.symbol != state.config.contract.identity.instrument
        || super::joint::controller::fingerprint(&domain.rules)?
            != super::joint::controller::fingerprint(&state.config.contract.limits)?
    {
        return Err("candidate domain uses stale or foreign contract rules".into());
    }
    let candidates = super::joint::controller::compile_candidates(domain, maximum_points)?;
    let mut result = DomainReport {
        core_sequence: state.sequence,
        rules_version: domain.rules.version,
        candidates: Vec::new(),
        visited_integer_points: candidates.len(),
        rejected: Vec::new(),
        scope_hash: super::joint::controller::fingerprint(domain)?,
    };
    for candidate in candidates {
        match state.preview_plan(&candidate.plan, now_ns, expires_ns) {
            Ok(next) => {
                let prepared_commands = candidate
                    .plan
                    .commands
                    .iter()
                    .filter(|c| {
                        next.commands
                            .get(&c.id)
                            .is_some_and(|i| i.status == CommandStatus::Prepared)
                    })
                    .count();
                let waiting_commands = candidate
                    .plan
                    .commands
                    .iter()
                    .filter(|c| {
                        next.commands
                            .get(&c.id)
                            .is_some_and(|i| i.status == CommandStatus::Waiting)
                    })
                    .count();
                result.candidates.push(Candidate {
                    id: candidate.id,
                    plan: candidate.plan,
                    resulting_mode_signature: super::joint::qvi_runtime::mode_signature(&next)?,
                    prepared_commands,
                    waiting_commands,
                });
            }
            Err(reason) => result.rejected.push((candidate.id, reason)),
        }
    }
    Ok(result)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoundDomain {
    pub legal: DomainReport,
    pub attached: Vec<String>,
    /// A legal order is not automatically supported by a calibrated local law.
    pub unsupported: Vec<(String, String)>,
}
/// Restrict the one model's command interventions to the current legal integer
/// domain. Existing calibrated posterior resets are retained; this function
/// never invents queue initialization or an execution response for a new quote.
pub fn bind(
    program: &mut crate::joint::compile::Program,
    source_mode: usize,
    state: &State,
    information: &crate::joint::qvi::State,
    domain: &Domain,
    window: (u64, u64),
    maximum_points: usize,
) -> Result<BoundDomain> {
    use crate::joint::controller::fingerprint;
    let signature = |state: &State| match &program.execution {
        Some(execution) => execution.signature(state, &program.binding.features),
        None => crate::joint::qvi_runtime::mode_signature(state),
    };
    if information.mode != source_mode
        || !program
            .identity
            .same_market_rules(&state.config.contract.identity)
        || program.binding.mode_signatures.get(source_mode) != Some(&signature(state)?)
        || source_mode >= program.modes.len()
    {
        return Err("action binding uses another market, source mode or contract".into());
    }
    if let Some(contract) = &program.contract
        && fingerprint(contract)? != fingerprint(&state.config.contract)?
    {
        return Err("action binding contract facts changed".into());
    }
    let mut legal = compile(state, domain, window.0, window.1, maximum_points)?;
    let mut unsupported = Vec::new();
    let mut supported_signatures = std::collections::BTreeMap::new();
    for candidate in &mut legal.candidates {
        let next = state.preview_plan(&candidate.plan, window.0, window.1)?;
        match signature(&next) {
            Ok(exact) => {
                candidate.resulting_mode_signature = exact.clone();
                supported_signatures.insert(candidate.plan.binding_key()?, exact);
            }
            Err(reason) => unsupported.push((
                candidate.id.clone(),
                format!("legal plan outside model execution representation: {reason}"),
            )),
        }
    }
    let candidates = legal
        .candidates
        .iter()
        .map(|c| Ok((c.plan.binding_key()?, c)))
        .collect::<Result<std::collections::BTreeMap<_, _>>>()?;
    let mut supported = Vec::new();
    let mut matched = std::collections::BTreeSet::new();
    for intervention in &program.modes[source_mode].interventions {
        let plan = match &program.execution {
            Some(execution) => execution
                .instantiate(
                    source_mode,
                    &intervention.id,
                    information,
                    state,
                    &program.binding.features,
                    program
                        .hidden_states
                        .checked_sub(1)
                        .ok_or("empty model hidden support")?,
                )?
                .unwrap_or_else(|| intervention.plan.clone()),
            None => intervention.plan.clone(),
        };
        let hash = plan.binding_key()?;
        let Some(_candidate) = candidates.get(&hash) else {
            unsupported.push((
                intervention.id.clone(),
                "outside current legal integer domain".into(),
            ));
            continue;
        };
        if plan.commands.is_empty()
            || !supported_signatures.contains_key(&hash)
            || program.binding.mode_signatures.get(intervention.reset.mode)
                != supported_signatures.get(&hash)
        {
            unsupported.push((
                intervention.id.clone(),
                "calibrated command reset differs from exact FSM preview".into(),
            ));
            continue;
        }
        if !matched.insert(hash) {
            return Err("same command plan has competing posterior-reset templates".into());
        }
        supported.push(intervention.clone());
    }
    for (hash, candidate) in candidates {
        if !candidate.plan.commands.is_empty() && !matched.contains(&hash) {
            unsupported.push((
                candidate.id.clone(),
                "legal plan lacks calibrated local execution support".into(),
            ));
        }
    }
    let attached: Vec<String> = supported.iter().map(|i| i.id.clone()).collect();
    let mut next = program.clone();
    next.contract = Some(state.config.contract.clone());
    next.modes[source_mode].interventions = supported;
    if let Some(execution) = &mut next.execution {
        execution.templates.retain(|template| {
            template.mode != source_mode || attached.contains(&template.action_id)
        });
    }
    next.model()?;
    *program = next;
    Ok(BoundDomain {
        legal,
        attached,
        unsupported,
    })
}
