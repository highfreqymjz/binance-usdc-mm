//! Release builder (final design §5–§7, §9; #96, #110): generates the whole
//! joint program of a Binance USDⓈ-M USDC perpetual from the venue rules in
//! the contract, an explicit evaluation mandate ([`Generator`]) and the
//! market laws fitted on the instance's own real evidence, so no
//! `ReleaseBuild` is written by hand. It runs inside `calibrate-release`
//! (a calibration `Plan` with `generate`), so `verify-release --dataset
//! --plan` recomputes the same fits, the same program and the same
//! qualifications. Offline; never sends anything.
//!
//! # Model
//!
//! Reachability starts from the supplied actual posterior catalog and closes
//! every supported physical sweep, command DAG transition and joint action.
//! Each active order and priced unresolved command has its own frozen price.
//! Theta indexes statistical hypotheses only; sparse per-command effects and
//! explicit physical activation priority remain in the joint branch state.
//! Shared sweeps are guarded by actual price ordering and FIFO, then book each
//! fill once through the Core's self-financing wealth compiler. Construction
//! capacities are explicit: exhausting one fails, never truncates support.
//!
//! Market fits and declared execution priors do not qualify own-action
//! counterfactuals. Public-only releases remain diagnostic until real evidence
//! qualifies their model and actions. No network send occurs in this builder.
use crate::{
    Result,
    release_calibration::{
        HawkesChannelPlan, HawkesPlan, Plan, Report, hawkes_request, split_time,
    },
    training_export::{Dataset, Spec},
};
use mm_core::{
    contracts::{Contract, ModelRecovery, ReleaseBuild, SupportDomain},
    engine::CommandStatus,
    joint::{
        belief_qvi::{
            Affine, FactorSpec, FlowSpec, HiddenHypothesis, InterventionSpec, MarkedObservation,
            Nonlinear, Reset, RiskBudget,
        },
        compile::{
            AdverseSelection, AdverseSelectionReset, EdgeAccounting, ErrorEstimation, Estimate,
            JointWealthAttachment, LocalPath, MemoryAttachment, ModeSpec, Program,
        },
        fitting::{self, DiffusionRequest},
        hawkes::{EventKind, Mark, MarkContext, Parameters},
        numeric::FitOptions,
        parametric::{
            Catalog, CatalogCommand, CatalogCommandAction, CatalogMode, CatalogOrderRef,
            CatalogState, CatalogTransport, Execution, OrderPending, Price, SideState, Slot,
            Template, TemplateAction, TemplateCommand, execution_label,
        },
        qvi::{Domain, Options, State},
        qvi_runtime::{Binding, Feature, FeatureObservation},
        wealth::{FillLeg, LinearWealth, Liquidity},
    },
    observation::Schema,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

fn required_nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}

/// The one flow of every mode: the market runs while the model waits.
pub const FLOW: &str = "market";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointGeneration {
    /// Actual posterior seed; no generated or simulated order identities are accepted.
    pub seed: mm_core::joint::belief_qvi::JointPosterior,
    /// Exact source structures indexed by the supplied posterior modes.
    pub seed_catalog: Vec<CatalogState>,
    /// Required for any filtered history, active orders, unresolved commands or pending notifications.
    #[serde(deserialize_with = "required_nullable")]
    pub seed_law: Option<SeedLaw>,
    #[serde(deserialize_with = "required_nullable")]
    pub path_risk: Option<mm_core::risk::PathRiskContract>,
    /// Explicit response law for requests whose target already physically ended.
    /// A missing law does not mean such requests never receive a response.
    #[serde(deserialize_with = "required_nullable")]
    pub terminal_target_receipts: Option<TerminalTargetReceipts>,
    #[serde(deserialize_with = "required_nullable")]
    pub amend_cancellation: Option<AmendCancellationGeneration>,
    /// Physical-time Hawkes law; never the public receive-time fit. Null:
    /// `calibrate` fits it from the evidence's exchange event clock (trade T,
    /// depth E) and binds the delivery law's calibration identity to it.
    #[serde(default)]
    pub physical_hawkes: Option<Parameters>,
    pub delivery: mm_core::joint::belief_qvi::NotificationLaw,
    pub maximum_branches: usize,
    pub maximum_pending: usize,
    /// Absolute error budget for one physical Hawkes memory jump (1/s).
    pub maximum_sweep_jump_error: f64,
    pub maximum_observations: usize,
    pub propagation: mm_core::joint::belief_qvi::Propagation,
    pub options: mm_core::joint::qvi::SparseOptions,
    /// Explicit same-kernel disposal policy; absence never invents an exit law.
    #[serde(deserialize_with = "required_nullable")]
    pub exit: Option<mm_core::joint::qvi_runtime::JointExitContract>,
    /// The mandate's disposal policy g generated on the generated catalog
    /// (exactly one of `exit` and this): at and after T cancel every quoting
    /// order, then close inventory with the identified reduce-only IOC,
    /// waiting for receipts while commands are unresolved (final design §4.2).
    #[serde(default)]
    pub generated_exit: Option<GeneratedExit>,
    /// Explicit IOC outcome law from identified own-action evidence; null offers no Reduce action.
    #[serde(deserialize_with = "required_nullable")]
    pub reduce: Option<ReduceGeneration>,
}

/// Capital and compact lot domain at the recorded reference mark.
/// Actual price, inventory and margin are checked by Core at decision time.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteSizing {
    pub capital_product_atoms: i128,
    pub protected_product_atoms: i128,
    /// Retained release-plan output: (catalog candidate, reference notional / capital).
    #[serde(default)]
    pub resolved: Vec<(i64, f64)>,
    #[serde(default)]
    pub mark_price_atoms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_lot_range: Option<[i64; 2]>,
}

/// Seed the finite execution catalog at integer subdivisions of the legal
/// domain. The catalog is model support, not a claim of quantity optimality.
pub fn resolve_sizing(g: &mut Generator, mark_price_atoms: i64) -> Result<()> {
    let Some(sizing) = g.sizing.as_mut() else {
        return Ok(());
    };
    if !g.order_lots.is_empty() {
        return Err("a sized mandate derives order_lots; leave them empty".into());
    }
    let base = sizing
        .capital_product_atoms
        .checked_sub(sizing.protected_product_atoms)
        .ok_or("sizing capital overflow")?
        .max(0);
    let contract = &g.contract;
    contract.validate()?;
    let tick = contract.units().tick;
    let price = mark_price_atoms - mark_price_atoms % tick;
    let lot = contract.units().lot;
    let mut reference_lot_range = None;
    if let Some((minimum, venue_maximum)) = contract.limits.quantity_domain(price, false)? {
        let per_lot = contract.notional(price, lot)?;
        // Lots C_base can margin: notional ≤ C_base / initial-margin rate.
        let marginable = base
            .checked_mul(contract.initial_margin_denominator)
            .ok_or("sizing overflow")?
            / contract
                .initial_margin_numerator
                .checked_mul(per_lot)
                .filter(|d| *d > 0)
                .ok_or("invalid initial margin or notional")?;
        let maximum = i128::from(venue_maximum)
            .min(i128::from(g.maximum_inventory_lots))
            .min(marginable);
        if i128::from(minimum) <= maximum {
            let maximum = i64::try_from(maximum).map_err(|_| "sizing overflow")?;
            reference_lot_range = Some([minimum, maximum]);
        }
    }
    const MAXIMUM_MAKER_SEEDS: usize = 5;
    let candidates = match reference_lot_range {
        Some([minimum, maximum]) if minimum <= Catalog::MAX_SUPPORTED_ORDER_LOTS => {
            let maximum = maximum.min(Catalog::MAX_SUPPORTED_ORDER_LOTS);
            Catalog::maker_lot_seeds([minimum, maximum], MAXIMUM_MAKER_SEEDS)?
        }
        _ => Vec::new(),
    };

    let mut catalog_lots: std::collections::BTreeSet<_> = candidates.iter().copied().collect();
    if let Some(joint) = &g.joint {
        // The actual seed and independently identified reduce-only laws must
        // remain representable even when their sizes are not Maker candidates.
        for state in &joint.seed_catalog {
            for (_, side) in &state.sides {
                if let SideState::Order { total_lots, pending, .. } = side {
                    catalog_lots.insert(*total_lots);
                    if let OrderPending::Amend { new_total_lots, .. } = pending {
                        catalog_lots.insert(*new_total_lots);
                    }
                }
            }
            for command in &state.commands {
                match command.action {
                    CatalogCommandAction::Post { lots, .. } | CatalogCommandAction::Reduce { lots, .. } => {
                        catalog_lots.insert(lots);
                    }
                    CatalogCommandAction::Amend { total_lots, .. } => {
                        catalog_lots.insert(total_lots);
                    }
                    CatalogCommandAction::Cancel { .. } => {}
                }
            }
        }
        if let Some(reduce) = &joint.reduce {
            catalog_lots.extend(reduce.scopes.iter().map(|scope| scope.order_lots));
        }
    }
    if catalog_lots.is_empty() {
        return Err("NoFeasibleModelOrder: no legal Maker seed or released protection quantity".into());
    }
    sizing.resolved = candidates.into_iter().map(|q| {
        let quantity = q.checked_mul(lot).ok_or("sizing quantity overflow")?;
        Ok((q, contract.notional(price, quantity)? as f64 / base as f64))
    }).collect::<Result<_>>()?;
    sizing.mark_price_atoms = Some(price);
    sizing.reference_lot_range = reference_lot_range;
    g.order_lots = catalog_lots.into_iter().collect();
    Ok(())
}

/// Horizon and capacities of the generated disposal policy g.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedExit {
    /// Seconds after T by which g must be resolved (or continue on the tail).
    pub dispose_seconds: f64,
    /// Capacities; `end` is set to the disposal deadline.
    pub options: mm_core::joint::qvi::SparseOptions,
    #[serde(deserialize_with = "required_nullable")]
    pub tail: Option<mm_core::joint::qvi_runtime::JointExitTailContract>,
}

/// The g action of one generated mode. With an unresolved command: wait for
/// its receipt. With quoting orders: the concurrent cancellation of the most
/// of them the command capacity allows. Then, with inventory: the largest
/// identified reduce-only IOC on the closing side. Otherwise: wait.
fn exit_action(mode: &CatalogMode, drafts: &[ActionDraft]) -> Result<String> {
    if !mode.commands.is_empty() {
        return Ok(FLOW.into());
    }
    let mut quoting = std::collections::BTreeSet::new();
    for side in [1i8, -1] {
        for (rank, (_, state)) in live(mode, side).iter().enumerate() {
            if let SideState::Order {
                reduce_only: false,
                pending: OrderPending::Resting,
                ..
            } = state
            {
                quoting.insert((side, rank));
            }
        }
    }
    if !quoting.is_empty() {
        return drafts
            .iter()
            .filter_map(|draft| {
                let mut slots = std::collections::BTreeSet::new();
                for command in &draft.commands {
                    match &command.action {
                        TemplateAction::Cancel { slot } if command.after_ack.is_empty() => {
                            if !quoting.contains(&(slot.side, slot.index)) {
                                return None;
                            }
                            slots.insert((slot.side, slot.index));
                        }
                        _ => return None,
                    }
                }
                Some((slots.len(), draft))
            })
            .max_by(|(a, x), (b, y)| a.cmp(b).then_with(|| y.id.cmp(&x.id)))
            .map(|(_, draft)| draft.id.clone())
            .ok_or_else(|| {
                format!(
                    "disposal g cannot cancel the quoting orders of mode {}: no generated cancellation",
                    mode.name
                )
            });
    }
    if mode.inventory_lots != 0 {
        let side = -mode.inventory_lots.signum() as i8;
        return drafts
            .iter()
            .filter_map(|draft| match draft.commands.as_slice() {
                [command] => match &command.action {
                    TemplateAction::Reduce { side: s, lots, .. }
                        if *s == side && *lots <= mode.inventory_lots.abs() =>
                    {
                        Some((*lots, draft))
                    }
                    _ => None,
                },
                _ => None,
            })
            .max_by(|(a, x), (b, y)| a.cmp(b).then_with(|| y.id.cmp(&x.id)))
            .map(|(_, draft)| draft.id.clone())
            .ok_or_else(|| {
                format!(
                    "disposal g cannot reduce inventory {} lots of mode {}: no identified reduce-only IOC",
                    mode.inventory_lots, mode.name
                )
            });
    }
    Ok(FLOW.into())
}

/// The exact source law of an already filtered posterior. Event references
/// are semantic digests, so catalog/BFS numbering is never treated as identity.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedLaw {
    pub time_origin_ns: u64,
    pub model: mm_core::joint::belief_qvi::Model,
    pub law: mm_core::joint::belief_qvi::JointLaw,
    pub events: Vec<SeedEventReference>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedEventReference {
    pub source_event: usize,
    pub semantic_sha256: String,
}
/// Stable identity includes every physical kernel/wealth/reset and notification
/// field, with structural mode identities substituted for ephemeral indices.
pub fn seed_event_identity(
    model: &mm_core::joint::belief_qvi::Model,
    law: &mm_core::joint::belief_qvi::JointLaw,
    event: usize,
) -> Result<String> {
    let mut binding = law
        .events
        .get(event)
        .ok_or("seed source event absent")?
        .clone();
    let source = binding.mode;
    let mode = model
        .modes
        .get(source)
        .ok_or("seed event source mode absent")?;
    let flow = mode
        .flows
        .iter()
        .find(|flow| flow.id == binding.flow)
        .ok_or("seed event source flow absent")?;
    let mut observation = flow
        .observations
        .iter()
        .find(|observation| observation.label == binding.label)
        .ok_or("seed event physical observation absent")?
        .clone();
    let destination = observation.reset.mode;
    let source_catalog = law
        .catalog
        .get(source)
        .ok_or("seed event source structure absent")?;
    let destination_catalog = law
        .catalog
        .get(destination)
        .ok_or("seed event destination structure absent")?;
    binding.mode = 0;
    observation.reset.mode = 0;
    fingerprint(&(
        "physical-event-semantic-v2-sweep",
        &model.identity,
        model.dimension,
        model.hidden_states,
        &model.hypotheses,
        law.lot_atoms,
        &law.path_risk,
        &law.delivery,
        (&source_catalog.signature, &destination_catalog.signature),
        (&binding, &observation),
        (
            law.order_price_fields.get(source),
            law.command_price_fields.get(source),
        ),
        (
            law.order_price_fields.get(destination),
            law.command_price_fields.get(destination),
        ),
    ))
}

fn seed_mode_dynamics_identity(
    model: &mm_core::joint::belief_qvi::Model,
    law: &mm_core::joint::belief_qvi::JointLaw,
    mode: usize,
) -> Result<String> {
    let mut flows = model
        .modes
        .get(mode)
        .ok_or("seed dynamics mode absent")?
        .flows
        .clone();
    flows.sort_by(|a, b| a.id.cmp(&b.id));
    let mut destinations = Vec::new();
    for flow in &mut flows {
        flow.observations.sort_by(|a, b| a.label.cmp(&b.label));
        if let Some(scheduled) = &mut flow.scheduled {
            scheduled.observations.sort_by(|a, b| a.label.cmp(&b.label));
        }
        for observation in flow
            .observations
            .iter_mut()
            .chain(flow.scheduled.iter_mut().flat_map(|s| &mut s.observations))
        {
            destinations.push(
                law.catalog
                    .get(observation.reset.mode)
                    .ok_or("seed dynamics destination absent")?
                    .signature
                    .clone(),
            );
            observation.reset.mode = 0;
        }
    }
    let mut physical = law
        .events
        .iter()
        .enumerate()
        .filter(|(_, e)| e.mode == mode)
        .map(|(i, _)| seed_event_identity(model, law, i))
        .collect::<Result<Vec<_>>>()?;
    physical.sort();
    let mut activation = law
        .command_activations
        .iter()
        .filter(|a| a.mode == mode)
        .cloned()
        .collect::<Vec<_>>();
    for item in &mut activation {
        item.mode = 0;
    }
    activation.sort_by_key(|a| a.command);
    let mut others = law
        .other_events
        .iter()
        .filter(|a| a.mode == mode)
        .cloned()
        .collect::<Vec<_>>();
    for item in &mut others {
        item.mode = 0;
    }
    others.sort_by(|a, b| (&a.flow, &a.label).cmp(&(&b.flow, &b.label)));
    let mut local = law
        .local_execution
        .iter()
        .filter(|a| a.mode == mode)
        .cloned()
        .collect::<Vec<_>>();
    local.sort_by_key(|a| (a.command, format!("{:?}", a.status)));
    let mut local_destinations = Vec::with_capacity(local.len());
    for item in &mut local {
        local_destinations.push(
            law.catalog
                .get(item.reset.mode)
                .ok_or("seed local execution destination absent")?
                .signature
                .clone(),
        );
        item.mode = 0;
        item.reset.mode = 0;
    }
    fingerprint(&(
        flows,
        destinations,
        physical,
        activation,
        others,
        local,
        local_destinations,
    ))
}

fn validate_seed_mode_dynamics(
    old_model: &mm_core::joint::belief_qvi::Model,
    old_law: &mm_core::joint::belief_qvi::JointLaw,
    old_mode: usize,
    new_model: &mm_core::joint::belief_qvi::Model,
    new_law: &mm_core::joint::belief_qvi::JointLaw,
    new_mode: usize,
) -> Result<()> {
    if seed_mode_dynamics_identity(old_model, old_law, old_mode)?
        != seed_mode_dynamics_identity(new_model, new_law, new_mode)?
    {
        return Err(
            "RequiresCausalRefilter: physical, observation or silent-flow dynamics changed".into(),
        );
    }
    Ok(())
}
fn migrate_seed_events(g: &Generator, seed_map: &[usize], program: &mut Program) -> Result<()> {
    let joint = g.joint.as_ref().ok_or("joint generation absent")?;
    let Some(source) = &joint.seed_law else {
        if !joint.seed.consumed.is_empty()
            || !joint.seed.confirmed_fills.is_empty()
            || !joint.seed.received_fills.is_empty()
            || !joint.seed.completed_commands.is_empty()
            || !joint.seed.confirmed_completions.is_empty()
            || !joint.seed.terminal_claims.is_empty()
            || !joint.seed.known_commands.is_empty()
            || joint.seed.known_order_keys.iter().any(Option::is_some)
            || joint.seed.branches.iter().any(|branch| {
                !branch.pending.is_empty()
                    || !branch.unnotified.is_empty()
                    || !branch.commands.is_empty()
                    || branch.order_keys.iter().any(Option::is_some)
            })
        {
            return Err("RequiresCausalRefilter: active posterior needs its original seed_law and semantic event references".into());
        }
        return Ok(());
    };
    if source.time_origin_ns != g.time_origin_ns {
        return Err("RequiresCausalRefilter: seed model time origin changed".into());
    }
    source.model.validate()?;
    source.law.validate(&source.model)?;
    source.model.validate_joint(&source.law, &joint.seed)?;
    let seed_modes = seed_catalog(g)?.modes(g.contract.units().lot)?;
    if source.law.catalog.len() != seed_modes.len()
        || source
            .law
            .catalog
            .iter()
            .zip(&seed_modes)
            .any(|(a, b)| a.signature != b.signature)
    {
        return Err("seed_catalog is not the original posterior law catalog".into());
    }
    let model = program.model()?;
    let runtime = program.joint.as_ref().ok_or("new joint runtime absent")?;
    let law = &runtime.law;
    if source.law.sweep_marks != law.sweep_marks
        || source.law.lot_atoms != law.lot_atoms
        || source.model.dimension != model.dimension
        || source.model.hidden_states != model.hidden_states
        || fingerprint(&source.model.hypotheses)? != fingerprint(&model.hypotheses)?
        || fingerprint(&source.law.delivery)? != fingerprint(&law.delivery)?
        || fingerprint(&source.law.path_risk)? != fingerprint(&law.path_risk)?
    {
        return Err(
            "RequiresCausalRefilter: posterior parameter, delivery or risk law changed".into(),
        );
    }
    // A coordinate only survives migration when it retains its original field.
    for (old, new) in seed_map.iter().copied().enumerate() {
        validate_seed_mode_dynamics(&source.model, &source.law, old, &model, law, new)?;
        if fingerprint(&(
            source.law.order_price_fields.get(old),
            source.law.command_price_fields.get(old),
        ))? != fingerprint(&(
            law.order_price_fields.get(new),
            law.command_price_fields.get(new),
        ))? {
            return Err("RequiresCausalRefilter: seed price coordinate semantics changed".into());
        }
    }
    let needed: std::collections::BTreeSet<_> = joint
        .seed
        .branches
        .iter()
        .flat_map(|branch| branch.pending.iter().map(|pending| pending.event))
        .collect();
    let mut supplied = BTreeMap::new();
    for reference in &source.events {
        if !needed.contains(&reference.source_event)
            || supplied
                .insert(reference.source_event, reference.semantic_sha256.clone())
                .is_some()
            || seed_event_identity(&source.model, &source.law, reference.source_event)?
                != reference.semantic_sha256
        {
            return Err(
                "seed event references must identify exactly the pending source events".into(),
            );
        }
    }
    if supplied.len() != needed.len() {
        return Err("pending seed notification lacks a required semantic source reference".into());
    }
    let mut targets: BTreeMap<String, usize> = BTreeMap::new();
    for event in 0..law.events.len() {
        let identity = seed_event_identity(&model, law, event)?;
        if targets.insert(identity, event).is_some() {
            return Err("new law has ambiguous physical event semantic identity".into());
        }
    }
    let mut mapping = BTreeMap::new();
    for (event, identity) in supplied {
        let target = targets.get(&identity).ok_or("RequiresCausalRefilter: pending event kernel/reset/wealth/delivery changed; re-filter real causal evidence under the new law")?;
        mapping.insert(event, *target);
    }
    let seed = program.joint_seed.as_mut().ok_or("generated seed absent")?;
    for branch in &mut seed.branches {
        for pending in &mut branch.pending {
            pending.event = *mapping
                .get(&pending.event)
                .ok_or("pending event migration absent")?;
        }
    }
    model.validate_joint(law, seed)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalTargetReceipts {
    pub evidence_sha256: String,
    pub cancel_rejection_rates_per_theta: Vec<f64>,
    pub amend_rejection_rates_per_theta: Vec<f64>,
}
impl TerminalTargetReceipts {
    fn validate(&self, hypotheses: usize) -> Result<()> {
        if self.evidence_sha256.len() != 64
            || !self.evidence_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || [
                &self.cancel_rejection_rates_per_theta,
                &self.amend_rejection_rates_per_theta,
            ]
            .iter()
            .any(|rates| {
                rates.len() != hypotheses || rates.iter().any(|r| !r.is_finite() || *r <= 0.0)
            })
        {
            return Err("invalid identified terminal-target rejection law".into());
        }
        Ok(())
    }
}

/// Identified timing law for a post-only amendment's physical effect and its
/// terminal cancellation receipt. Venue rules fix the quantity/price trigger;
/// these rates must come from real evidence, never from a fabricated delay.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AmendCancellationGeneration {
    pub evidence_sha256: String,
    pub activation_rates_per_theta: Vec<f64>,
    pub receipt_label: String,
    pub arrival_policy: mm_core::joint::belief_qvi::CompletionArrivalPolicy,
    pub receipt_rates_per_second: Vec<Vec<f64>>,
}
impl AmendCancellationGeneration {
    fn validate(&self, hypotheses: usize, phases: usize) -> Result<()> {
        if self.evidence_sha256.len() != 64
            || !self.evidence_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || self.receipt_label.is_empty()
            || self.activation_rates_per_theta.len() != hypotheses
            || self
                .activation_rates_per_theta
                .iter()
                .any(|r| !r.is_finite() || *r <= 0.0)
            || self.receipt_rates_per_second.len() != hypotheses
            || self.receipt_rates_per_second.iter().any(|row| {
                row.len() != phases
                    || row.iter().any(|r| !r.is_finite() || *r < 0.0)
                    || !row.iter().any(|r| *r > 0.0)
            })
        {
            return Err("invalid identified amendment effect/completion law".into());
        }
        Ok(())
    }
}

/// Finite IOC law, with all rates in inverse seconds and quantities in contract lots.
/// Its provenance hash is not a statistical qualification or trading authority.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReduceGeneration {
    pub evidence_sha256: String,
    pub scopes: Vec<ReduceScope>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReduceScope {
    pub inventory_lots: i64,
    pub side: i8,
    pub order_lots: i64,
    pub outcomes: Vec<ReduceOutcome>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReduceOutcome {
    pub id: String,
    pub filled_lots: i64,
    pub price_improvement_ticks: i64,
    /// Competing physical result intensities, indexed by execution hypothesis (not effect bits).
    pub intensity_per_second: Vec<f64>,
    pub receipt_label: String,
    pub arrival_policy: mm_core::joint::belief_qvi::CompletionArrivalPolicy,
    /// Receipt intensities by execution hypothesis and delivery phase.
    pub receipt_rates_per_second: Vec<Vec<f64>>,
    /// Single-arrival terminal mark probabilities by hypothesis and phase.
    pub fill_probability: Vec<Vec<f64>>,
    #[serde(deserialize_with = "required_nullable")]
    pub public_label: Option<String>,
}
impl ReduceGeneration {
    fn validate(&self, g: &Generator) -> Result<()> {
        if self.evidence_sha256.len() != 64
            || !self.evidence_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || self.scopes.is_empty()
        {
            return Err("incomplete explicit IOC outcome evidence or delivery scope".into());
        }
        let phases = g
            .joint
            .as_ref()
            .and_then(|j| j.delivery.hypotheses.first())
            .ok_or("IOC law requires explicit notification phases")?
            .initial
            .len();
        let mut scopes = std::collections::BTreeSet::new();
        for scope in &self.scopes {
            if ![-1, 1].contains(&scope.side)
                || scope.order_lots <= 0
                || !g.order_lots.contains(&scope.order_lots)
                || scope.inventory_lots.unsigned_abs() > g.maximum_inventory_lots as u64
                || i128::from(scope.inventory_lots) * i128::from(scope.side) >= 0
                || i128::from(scope.order_lots) > i128::from(scope.inventory_lots).abs()
                || scope.outcomes.is_empty()
                || !scopes.insert((scope.inventory_lots, scope.side, scope.order_lots))
            {
                return Err("IOC scope does not strictly reduce a supported inventory".into());
            }
            let mut outcomes = std::collections::BTreeSet::new();
            let mut total = vec![0.0; g.hypotheses.len()];
            for outcome in &scope.outcomes {
                if outcome.id.is_empty()
                    || !outcomes.insert(outcome.id.clone())
                    || outcome.filled_lots < 0
                    || outcome.filled_lots > scope.order_lots
                    || outcome.price_improvement_ticks < 0
                    || outcome.filled_lots == 0 && outcome.price_improvement_ticks != 0
                    || !["FILLED", "EXPIRED", "REJECTED"].contains(&outcome.receipt_label.as_str())
                    || (outcome.receipt_label == "FILLED")
                        != (outcome.filled_lots == scope.order_lots)
                    || outcome.receipt_label == "REJECTED" && outcome.filled_lots != 0
                    || outcome
                        .public_label
                        .as_ref()
                        .is_some_and(|label| label.is_empty())
                    || outcome.intensity_per_second.len() != total.len()
                    || outcome.receipt_rates_per_second.len() != total.len()
                    || outcome.fill_probability.len() != total.len()
                    || outcome
                        .receipt_rates_per_second
                        .iter()
                        .any(|row| row.len() != phases)
                    || outcome
                        .fill_probability
                        .iter()
                        .any(|row| row.len() != phases)
                    || outcome
                        .intensity_per_second
                        .iter()
                        .any(|r| !r.is_finite() || *r < 0.0)
                    || outcome.intensity_per_second.iter().all(|rate| *rate == 0.0)
                    || outcome
                        .receipt_rates_per_second
                        .iter()
                        .flatten()
                        .any(|r| !r.is_finite() || *r < 0.0)
                    || outcome
                        .fill_probability
                        .iter()
                        .flatten()
                        .any(|p| !p.is_finite() || !(0.0..=1.0).contains(p))
                    || outcome.filled_lots == 0
                        && outcome.fill_probability.iter().flatten().any(|p| *p != 0.0)
                {
                    return Err(
                        "invalid IOC competing outcome quantity, price, status or rate".into(),
                    );
                }
                for (i, rate) in outcome.intensity_per_second.iter().enumerate() {
                    total[i] += rate;
                    if *rate > 0.0
                        && outcome.receipt_rates_per_second[i]
                            .iter()
                            .all(|r| *r == 0.0)
                        && outcome.fill_probability[i].iter().all(|p| *p == 0.0)
                    {
                        return Err("IOC outcome has no completion arrival support".into());
                    }
                }
            }
            if total.iter().any(|r| !r.is_finite() || *r <= 0.0) {
                return Err("IOC competing outcome law lacks a hypothesis".into());
            }
        }
        Ok(())
    }
}

/// Configured construction limits, not measurements of a solved graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratorCapacity {
    /// Reachable execution modes; None until `calibrate` has fitted the
    /// physical-time Hawkes the reachable fill transitions are built from.
    pub modes: Option<usize>,
    pub hidden_states: usize,
    pub continuous_coordinates: usize,
    pub maximum_reachable_states: usize,
    pub maximum_actions: usize,
    pub maximum_outcomes: usize,
    pub maximum_depth: usize,
}

/// The evaluation mandate and declared priors of a generated release. For
/// a Shadow it is observation-only and grants no authority; a Real
/// authorization is separate and explicit (final design §4.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Generator {
    /// Immutable origin shared by training and every value/filter coordinate.
    pub time_origin_ns: u64,
    /// Explicit physical calibration and notification transport; null is diagnostic only.
    #[serde(deserialize_with = "required_nullable")]
    pub joint: Option<JointGeneration>,
    /// The service contract (venue rules, units, fee schedule).
    pub contract: Contract,
    /// Absolute authorization end T (ns); the value window is
    /// `[T - window_seconds, T]`, earlier decisions use the far-horizon
    /// bounds.
    pub expires_ns: u64,
    pub window_seconds: f64,
    pub time_step_seconds: f64,
    pub maximum_steps: usize,
    pub maximum_review_seconds: f64,
    /// Shortest review plan δ the online controller may choose (s): at least
    /// the deployed receive-to-decision loop. Wait flows are offered with
    /// δ = maximum_review_seconds / 2^k down to it (final design §8.1).
    pub minimum_review_seconds: f64,
    /// Order slots per side.
    pub levels: usize,
    /// Independent unresolved-command capacity, including waiting DAG children.
    pub maximum_commands: usize,
    /// Order sizes (lots) a post, an amend or a reduce may use. With
    /// `sizing` it is left empty in the mandate and derived by `release-plan`.
    pub order_lots: Vec<i64>,
    /// Capital-normalized quantity domain (Jacky 2026-11-17): the candidate
    /// sizes are derived from the authorized capital and the venue's legal
    /// quantity at the recorded official mark, never a fixed amount table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizing: Option<QuoteSizing>,
    pub maximum_inventory_lots: i64,
    /// Price offsets (ticks from the touch, 0 joins it, negative behind)
    /// a post may use.
    pub post_offsets: Vec<i64>,
    pub edge_points: usize,
    pub memory_points: usize,
    /// Book levels per side of the depth imbalance the Hawkes baseline
    /// conditions on (`Feature::DepthImbalance`), and its mesh points.
    pub imbalance_levels: usize,
    pub imbalance_points: usize,
    pub maximum_nodes: usize,
    pub holdout_fraction: f64,
    /// Sampling scale (s) of the edges' mean-reverting fit.
    pub edge_sampling_seconds: f64,
    /// Declared priors, not identified by public data: market volume ahead
    /// of the order of each rank (lots, nondecreasing; own orders at better
    /// ranks are added on top), command delays (s), the one-way delay
    /// (s, at most the receipt delay) after which a sent command takes
    /// effect at the venue, and the post-fill mark displacement (bp,
    /// positive in the order's favour).
    pub queue_ahead_lots: Vec<i64>,
    pub receipt_seconds: f64,
    pub activation_seconds: f64,
    /// Market volume (lots, nondecreasing) resting at the price levels
    /// strictly better than an own order: entry k is the cumulative volume
    /// of the k+1 levels in front of an order k+1 ticks behind its touch;
    /// the last entry also stands for every greater distance. An aggressor
    /// trade fills an order only after this volume and the queue at the
    /// order's own level, so a quote further from the touch is filled by
    /// fewer trades. Empty: every order is valued as if at the touch (the
    /// law of releases built before this field). The service's model
    /// lifecycle measures it from the committed book at the seed state
    /// (`depth_ahead_levels`); given by hand it is a declared prior.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depth_ahead_lots: Vec<i64>,
    /// Largest share (0..1) an own order may hold of the book level it
    /// joins inside the supported action domain (§5.3).
    pub maximum_level_share: f64,
    /// The joint belief over own-execution parameters (review of #132,
    /// item 4): a finite grid of hypotheses θ_i, each scaling the declared
    /// queue-ahead and command delays, with its prior weight. They are the
    /// hidden states of the information model: the online filter updates
    /// b(θ) from own fills, no-fill survival and receipt times through the
    /// same kernels the QVI values (static parameters, no transitions).
    pub hypotheses: Vec<ExecutionHypothesis>,
    /// Transition rates between hypotheses (1/s): `regime_rates[i][j]` is
    /// the rate q_ij of θ_i → θ_j in the joint generator, so the posterior
    /// can follow a market that changes regime inside the declared support
    /// instead of converging once and staying. The same rates enter the
    /// filter's propagation and the QVI's kernel. Empty: static hypotheses.
    /// Declared by the mandate; a support the market leaves is a model
    /// rebuild, not a larger rate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regime_rates: Vec<Vec<f64>>,
    /// Upper bounds of an estimate of `regime_rates` from this calibration's
    /// own data (same shape; an edge with bound 0 stays 0). Given, the
    /// calibration maximizes the hidden-regime likelihood of the recorded
    /// aggressor stream under the physical-time Hawkes law
    /// (`fitting::fit_regime_rates`), starting at `regime_rates`, and uses
    /// the estimate only if it improves the training and the held-out part
    /// of the record; the report says which. Empty: `regime_rates` are used
    /// as declared. The service gives the mandate's rates here, and the
    /// installed model's as the start, when it rebuilds a misfit model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regime_rate_bounds: Vec<Vec<f64>>,
    /// Cells of the posterior simplex lattice (with more than one
    /// hypothesis).
    pub posterior_cells: usize,
    /// Delegated path-loss budget (money) of the release and its mesh
    /// points (review of #132, item 7): a persistent resource r every own
    /// fill consumes by its adverse-selection bound; at T the close-out of
    /// the worst reachable inventory must fit in what is left. Set by the
    /// user's mandate, never inferred.
    pub loss_budget: f64,
    pub loss_points: usize,
    /// Authorized protective reduce: ticks its reduce-only IOC limit
    /// crosses beyond the side's own best price (the mandate's exit
    /// aggressiveness, declared, never estimated).
    pub reduce_cross_ticks: i64,
    /// The venue's next funding settlement (ns, Binance premiumIndex
    /// `nextFundingTime`): the authorization must end before it, so no
    /// funding cash flow falls inside the solved problem.
    pub next_funding_ns: u64,
    pub displacement_bp: f64,
    pub exit_ticks: f64,
    /// Declared failure branch of the terminal exit: its probability and
    /// the ticks from the mark the position is closed at after a failed or
    /// delayed exit (final design §4.2).
    pub failed_exit_probability: f64,
    pub failed_exit_ticks: f64,
    pub drift_bound_ticks_per_second: f64,
    /// z of the statistical perturbation.
    pub z: f64,
    pub recovery: ModelRecovery,
    pub support: SupportDomain,
    pub maximum_market_age_ns: u64,
    pub schema: Schema,
    /// Official mark variance (ticks²/s) from the fitted edge law: scales the
    /// edge OU diffusion under each hypothesis.
    #[serde(default)]
    pub mark_variance: f64,
    /// Jacobi depth-imbalance law (κ, θ, σ²): scales the imbalance axis under
    /// each hypothesis.
    #[serde(default)]
    pub imbalance: (f64, f64, f64),
    /// Relative standard error of the overall intensity scale of the
    /// released physical Hawkes law, set by `calibrate` from the fit: for a
    /// multiplicative scale m of a point-process intensity the Fisher
    /// information at the fitted law is the expected event count, so
    /// se(m) = 1/sqrt(training events). It is the estimation error of that
    /// one direction only; the other parameters' errors are not in it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub intensity_relative_se: f64,
}
/// One own-execution parameter hypothesis (see `Generator::hypotheses`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionHypothesis {
    pub id: String,
    /// Multiplies every rank's declared market volume ahead.
    pub queue_multiplier: f64,
    /// Multiplies declared physical activation and receipt delays. Local
    /// preparation/send transitions are authoritative deterministic facts.
    pub delay_multiplier: f64,
    /// Multiplies the official mark variance used for the edge OU
    /// dynamics, capturing uncertainty in mark dispersion that changes
    /// fill/wealth ordering.
    pub mark_variance_multiplier: f64,
    /// Multiplies the Jacobi depth-imbalance law's reversion strength and
    /// diffusion, capturing uncertainty in the imbalance axis that affects
    /// action ordering.
    pub imbalance_multiplier: f64,
    /// Multiplies the whole aggressor-trade intensity (baseline and
    /// excitation of every Hawkes channel) under this hypothesis: a market
    /// activity regime. Unlike the queue and delay multipliers it changes
    /// the likelihood of public trades and of public silence, so the online
    /// filter moves its weight on every public event and interval, and the
    /// QVI integrates fills and exits over the same regime-dependent kernel.
    /// The fitted Hawkes is the pooled law (multiplier 1); the grid is a
    /// declared hypothesis set, not a fitted regime model.
    #[serde(default = "unit_multiplier", skip_serializing_if = "is_unit_multiplier")]
    pub intensity_multiplier: f64,
    /// Places this hypothesis at so many standard errors of the fitted
    /// intensity scale: its intensity is further multiplied by
    /// `exp(k · z · se)`, with the mandate's `z` and the relative standard
    /// error `se` of the released Hawkes law's overall scale
    /// (`Generator::intensity_relative_se`, from the fit's own event count).
    /// The estimation error of the fit then enters the filter and the QVI
    /// as weight over a grid of laws, instead of a single fitted law being
    /// treated as exact. 0: the hypothesis sits at the fitted scale.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub intensity_standard_errors: f64,
    pub prior: f64,
}
/// Queue and latency multipliers are parameters of the same account-specific
/// execution law. Market intensity and switching rates belong to the other axis.
fn execution_coordinate(contract: &Contract, theta: &ExecutionHypothesis,
                        receipt: f64, activation: f64) -> Result<String> {
    fingerprint(&("builder-v17-queue-delay-v1", contract, theta.queue_multiplier,
                  receipt, activation, theta.delay_multiplier))
}

fn is_zero(value: &f64) -> bool {
    *value == 0.0
}
fn unit_multiplier() -> f64 {
    1.0
}
/// A unit multiplier is not written, so a mandate without regimes keeps the
/// bytes, and with them the plan and calibration identity, it had before.
fn is_unit_multiplier(value: &f64) -> bool {
    *value == 1.0
}
impl Generator {
    fn maker_lots(&self) -> impl Iterator<Item = &i64> {
        let explicit = self.sizing.is_none().then_some(self.order_lots.as_slice());
        explicit.into_iter().flatten().chain(
            self.sizing.iter().flat_map(|sizing| sizing.resolved.iter().map(|(lots, _)| lots)),
        )
    }

    fn validate(&self) -> Result<()> {
        let terminal_time =
            mm_core::joint::belief_qvi::model_time(self.time_origin_ns, self.expires_ns)?;
        let mut ids = std::collections::BTreeSet::new();
        let total: f64 = self.hypotheses.iter().map(|h| h.prior).sum();
        if self.hypotheses.is_empty()
            || self.hypotheses.iter().any(|h| {
                h.id.is_empty()
                    || !ids.insert(h.id.clone())
                    || !(h.queue_multiplier.is_finite() && h.queue_multiplier >= 0.0)
                    || !(h.delay_multiplier.is_finite() && h.delay_multiplier > 0.0)
                    || !(h.mark_variance_multiplier.is_finite() && h.mark_variance_multiplier > 0.0)
                    || !(h.imbalance_multiplier.is_finite() && h.imbalance_multiplier > 0.0)
                    || !(h.intensity_multiplier.is_finite() && h.intensity_multiplier > 0.0)
                    || !h.intensity_standard_errors.is_finite()
                    || !(h.prior.is_finite() && h.prior > 0.0)
            })
            || (total - 1.0).abs() > 1e-9
            // B3: the hidden effectiveness bits make the posterior a simplex
            // even with one hypothesis.
            || self.posterior_cells == 0
        {
            return Err("invalid execution hypotheses".into());
        }
        if !self.regime_rates.is_empty()
            && (self.regime_rates.len() != self.hypotheses.len()
                || self.regime_rates.iter().enumerate().any(|(i, row)| {
                    row.len() != self.hypotheses.len()
                        || row[i] != 0.0
                        || row.iter().any(|q| !q.is_finite() || *q < 0.0)
                }))
        {
            return Err(
                "invalid regime rates: one nonnegative row per hypothesis with a zero diagonal"
                    .into(),
            );
        }
        if !self.regime_rate_bounds.is_empty()
            && (self.regime_rate_bounds.len() != self.regime_rates.len()
                || self
                    .regime_rate_bounds
                    .iter()
                    .zip(&self.regime_rates)
                    .any(|(bounds, rates)| {
                        bounds.len() != rates.len()
                            || bounds
                                .iter()
                                .zip(rates)
                                .any(|(bound, rate)| !bound.is_finite() || *bound < 0.0 || rate > bound)
                    }))
        {
            return Err(
                "invalid regime rate bounds: the shape of the regime rates, each rate within its bound"
                    .into(),
            );
        }
        if self
            .hypotheses
            .iter()
            .any(|h| h.mark_variance_multiplier != 1.0 || h.imbalance_multiplier != 1.0)
        {
            return Err("NotIdentified: theta-dependent mark/depth diffusion is not represented by the common diffusion operator".into());
        }
        let positive = |x: f64| x.is_finite() && x > 0.0;
        if self.levels == 0
            || self.maximum_commands == 0
            || self.order_lots.is_empty()
            || self.order_lots.iter().any(|l| *l <= 0)
            || self.order_lots.windows(2).any(|w| w[0] >= w[1])
            || self.maximum_inventory_lots <= 0
            || self.post_offsets.is_empty()
            || self.queue_ahead_lots.len() != self.levels
            || self.queue_ahead_lots.windows(2).any(|w| w[0] > w[1])
            || self.queue_ahead_lots.iter().any(|a| *a < 0)
            || self.depth_ahead_lots.iter().any(|a| *a < 0)
            || self.depth_ahead_lots.windows(2).any(|w| w[0] > w[1])
            || self.edge_points < 2
            || self.memory_points < 2
            || self.imbalance_levels == 0
            || self.imbalance_points < 2
            || !positive(self.window_seconds)
            || !positive(self.time_step_seconds)
            || !positive(self.maximum_review_seconds)
            || !positive(self.minimum_review_seconds)
            || self.minimum_review_seconds > self.maximum_review_seconds
            || !positive(self.edge_sampling_seconds)
            || !positive(self.receipt_seconds)
            || !positive(self.activation_seconds)
            || !(self.maximum_level_share > 0.0 && self.maximum_level_share <= 1.0)
            || self.activation_seconds > self.receipt_seconds
            // Receipt bins need not be singleton lots: sweep and excitation
            // partitions refine them without redefining the observed label.
            || self.schema.trade_lots.first().is_none_or(|q| *q < 2)
            || self.schema.trade_lots.windows(2).any(|w| w[1] <= w[0])
            || !self.displacement_bp.is_finite()
            || !(self.exit_ticks.is_finite() && self.exit_ticks >= 0.0)
            || !(0.0..=1.0).contains(&self.failed_exit_probability)
            || !(self.failed_exit_ticks.is_finite() && self.failed_exit_ticks >= self.exit_ticks)
            || !(self.drift_bound_ticks_per_second.is_finite()
                && self.drift_bound_ticks_per_second >= 0.0)
            || !positive(self.z)
            || self.expires_ns == 0
            || terminal_time < self.window_seconds
            || self.reduce_cross_ticks < 1
            || !positive(self.loss_budget)
            || self.loss_points < 2
            || self.next_funding_ns <= self.expires_ns
        {
            return Err("invalid release generator".into());
        }
        if let Some(law) = self
            .joint
            .as_ref()
            .and_then(|joint| joint.terminal_target_receipts.as_ref())
        {
            law.validate(self.hypotheses.len())?;
        }
        if let Some(reduce) = self.joint.as_ref().and_then(|joint| joint.reduce.as_ref()) {
            reduce.validate(self)?;
        }
        Ok(())
    }
    /// Intensity scale of hypothesis `theta`: its declared regime multiplier
    /// and its place on the fitted scale's standard-error grid.
    fn intensity_scale(&self, theta: usize) -> f64 {
        let h = &self.hypotheses[theta];
        h.intensity_multiplier
            * (h.intensity_standard_errors * self.z * self.intensity_relative_se).exp()
    }
    /// Whether any hypothesis differs from the others in what public data
    /// can tell apart (a market law), not only in own-execution priors.
    fn has_market_hypotheses(&self) -> bool {
        !self.regime_rates.is_empty()
            || self
                .hypotheses
                .iter()
                .any(|h| h.intensity_multiplier != 1.0 || h.intensity_standard_errors != 0.0)
    }
    /// Theta is statistical uncertainty only. Command effects live sparsely in branches.
    fn hidden(&self) -> usize {
        self.hypotheses.len()
    }
    fn offset(&self) -> usize {
        self.hidden() - 1
    }
    fn dimension(&self) -> usize {
        self.offset() + 2 * self.levels + self.maximum_commands + 8
    }
    fn price_axis(&self, side: i8, rank: usize) -> usize {
        self.offset() + if side > 0 { rank } else { self.levels + rank }
    }
    fn command_axis(&self, index: usize) -> usize {
        self.offset() + 2 * self.levels + index
    }
    fn buy_memory(&self) -> usize {
        self.offset() + 2 * self.levels + self.maximum_commands
    }
    fn sell_memory(&self) -> usize {
        self.buy_memory() + 1
    }
    fn imbalance_axis(&self) -> usize {
        self.buy_memory() + 2
    }
    fn loss_axis(&self) -> usize {
        self.buy_memory() + 3
    }
    fn mark_axis(&self) -> usize {
        self.buy_memory() + 4
    }
    /// Conservative headroom of the actual request ledger. Each command
    /// consumes one unit; no refill is credited inside the window.
    fn request_axis(&self) -> usize {
        self.buy_memory() + 7
    }
    fn best_price_axis(&self, side: i8) -> usize {
        self.buy_memory() + if side > 0 { 5 } else { 6 }
    }
    /// Index of an axis among the bound features (the dataset's columns).
    fn feature_index(&self, axis: usize) -> usize {
        axis - self.offset()
    }
    /// The generator under hypothesis `h`: its queue-ahead, delays, mark
    /// variance and imbalance dynamics.
    fn under(&self, h: &ExecutionHypothesis) -> Generator {
        let mut g = self.clone();
        for a in &mut g.queue_ahead_lots {
            *a = (*a as f64 * h.queue_multiplier).round() as i64;
        }
        g.receipt_seconds *= h.delay_multiplier;
        g.activation_seconds *= h.delay_multiplier;
        g.mark_variance *= h.mark_variance_multiplier;
        g.imbalance.1 *= h.imbalance_multiplier;
        g.imbalance.2 *= h.imbalance_multiplier;
        g
    }
    /// The posterior simplex lattice axes.
    fn posterior_axes(&self) -> Vec<Vec<f64>> {
        let c = self.posterior_cells.max(1);
        (0..self.offset())
            .map(|_| (0..=c).map(|k| k as f64 / c as f64).collect())
            .collect()
    }
    /// Every submitted order and command retains an independent fixed price.
    pub fn features(&self) -> Vec<Feature> {
        bound_features(self.levels, self.maximum_commands, self.imbalance_levels)
    }
    fn observation(&self) -> Vec<FeatureObservation> {
        let mut rules =
            vec![FeatureObservation::Conditioned; 2 * self.levels + self.maximum_commands];
        rules.extend([
            FeatureObservation::Predicted { tolerance: 0.0 },
            FeatureObservation::Predicted { tolerance: 0.0 },
            FeatureObservation::Conditioned,
            FeatureObservation::Predicted { tolerance: 0.0 },
            FeatureObservation::Conditioned,
            FeatureObservation::Conditioned,
            FeatureObservation::Conditioned,
            // A Core resource, not a market measurement.
            FeatureObservation::Predicted { tolerance: 0.0 },
        ]);
        rules
    }
    fn catalog(&self) -> Result<Catalog> {
        Ok(build_graph(self)?.catalog)
    }
    /// Identity of the declared post-fill displacement prior the release
    /// books its own fills with (`compile::AdverseSelection`).
    pub fn displacement_estimate_sha256(&self) -> Result<String> {
        fingerprint(&("declared-displacement-prior", self.displacement_bp))
    }
    /// Reachable-state construction capacities; actual node and transition
    /// counts come from the compiled SparseSolution, never a Cartesian guess.
    pub fn size(&self) -> Result<GeneratorCapacity> {
        self.validate()?;
        let joint = self
            .joint
            .as_ref()
            .ok_or("joint generation contract missing")?;
        Ok(GeneratorCapacity {
            modes: if joint.physical_hawkes.is_some() {
                Some(self.catalog()?.modes(self.contract.units().lot)?.len())
            } else {
                None
            },
            hidden_states: self.hidden(),
            continuous_coordinates: self.dimension() - self.offset(),
            maximum_reachable_states: joint.options.maximum_states,
            maximum_actions: joint.options.maximum_actions,
            maximum_outcomes: joint.options.maximum_outcomes,
            maximum_depth: joint.options.maximum_depth,
        })
    }
    /// The seed carries actual independent market prices. Empty physical
    /// sides use BBO; live canonical sides use their immutable submitted limit.
    fn validate_joint_seed_prices(&self) -> Result<()> {
        let seed = &self
            .joint
            .as_ref()
            .ok_or("joint generation contract missing")?
            .seed;
        mm_core::joint::belief_qvi::model_instant_ns(self.time_origin_ns, seed.time)?;
        let modes = seed_catalog(self)?.modes(self.contract.units().lot)?;
        let tick = self.contract.units().tick as f64;
        let check = |mode: usize,
                     coordinates: &[f64],
                     keys: &[Option<mm_core::joint::belief_qvi::JointOrderBinding>],
                     commands: &[mm_core::joint::belief_qvi::JointCommandBinding]|
         -> Result<()> {
            if coordinates.len() != self.dimension()
                || coordinates.iter().any(|x| !x.is_finite())
                || [
                    self.mark_axis(),
                    self.best_price_axis(1),
                    self.best_price_axis(-1),
                ]
                .iter()
                .any(|axis| coordinates[*axis] <= 0.0)
                || coordinates[self.best_price_axis(1)] >= coordinates[self.best_price_axis(-1)]
            {
                return Err(
                    "joint seed requires positive Mark and uncrossed independent BBO prices".into(),
                );
            }
            let catalog = modes.get(mode).ok_or("joint seed mode outside catalog")?;
            for side in [1_i8, -1] {
                for (rank, (slot, _)) in live(catalog, side).iter().enumerate() {
                    let binding = keys
                        .get(*slot)
                        .and_then(Option::as_ref)
                        .ok_or("joint seed active order identity absent")?;
                    let atoms = binding
                        .price_atoms
                        .ok_or("joint seed submitted price absent")?;
                    let actual = coordinates[self.price_axis(side, rank)];
                    if atoms <= 0
                        || atoms % self.contract.units().tick != 0
                        || atoms.unsigned_abs() > (1_u64 << 53)
                        || actual != atoms as f64 / tick
                    {
                        return Err(
                            "joint seed independent order price disagrees with submitted limit"
                                .into(),
                        );
                    }
                }
            }
            if commands.len() != catalog.commands.len() {
                return Err("joint seed command bindings differ from catalog".into());
            }
            for (index, command) in catalog.commands.iter().enumerate() {
                if command.action.has_price() {
                    let result = commands[index]
                        .result
                        .as_ref()
                        .ok_or("joint seed priced command result identity absent")?;
                    let atoms = result
                        .price_atoms
                        .ok_or("joint seed frozen command price absent")?;
                    let actual = coordinates[self.command_axis(index)];
                    if atoms <= 0
                        || atoms % self.contract.units().tick != 0
                        || atoms.unsigned_abs() > (1_u64 << 53)
                        || actual != atoms as f64 / tick
                    {
                        return Err(
                            "joint seed command price differs from immutable result limit".into(),
                        );
                    }
                }
            }
            Ok(())
        };
        check(
            seed.known_mode,
            &seed.known_coordinates,
            &seed.known_order_keys,
            &seed.known_commands,
        )?;
        for branch in &seed.branches {
            check(
                branch.state.mode,
                &branch.state.coordinates,
                &branch.order_keys,
                &branch.commands,
            )?;
        }
        Ok(())
    }
    /// Export binds the same coordinates and causal seed as generation.
    /// An old flat synthetic prior cannot silently replace pending own orders.
    pub fn spec(&self) -> Result<Spec> {
        self.validate()?;
        let joint = self
            .joint
            .as_ref()
            .ok_or("joint generation contract missing")?;
        self.validate_joint_seed_prices()?;
        Ok(Spec {
            time_origin_ns: self.time_origin_ns,
            prior_time: joint.seed.time,
            features: self.features(),
            observation: self.observation(),
            initial: State {
                mode: joint.seed.known_mode,
                coordinates: joint.seed.known_coordinates.clone(),
            },
            initial_flow: FLOW.into(),
            support: self.support.clone(),
            maximum_market_age_ns: self.maximum_market_age_ns,
            schema: self.schema.clone(),
            batch_labels: None,
        })
    }
}

fn constant(value: f64, dimension: usize) -> Affine {
    Affine {
        intercept: value,
        coefficients: vec![0.0; dimension],
        nonlinear: vec![],
    }
}
fn identity(mode: usize, dimension: usize) -> Reset {
    Reset {
        couplings: vec![],
        mode,
        scale: vec![1.0; dimension],
        shift: vec![0.0; dimension],
    }
}
fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn fingerprint<T: Serialize>(value: &T) -> Result<String> {
    Ok(sha256(
        &serde_json::to_vec(value).map_err(|e| e.to_string())?,
    ))
}

/// What the generator takes from the fits.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketLaw {
    pub hawkes: Parameters,
    /// Per side (bid, ask): OU (kappa, theta, variance) of the best edge.
    pub ou: [(f64, f64, f64); 2],
    /// Variance per second (ticks²) of the official mark: the common
    /// factor of every live own order's edge.
    pub mark_variance: f64,
    pub edge_mesh: [Vec<f64>; 2],
    pub memory_mesh: Vec<f64>,
    /// Jacobi law of the depth imbalance x ∈ [−1, 1]: dx = κ(θ − x)dt +
    /// σ·sqrt(1 − x²)dW, as (κ, θ, σ²); variance 0 at ±1, so the closed
    /// interval is the whole domain (no truncation).
    pub imbalance: (f64, f64, f64),
    pub imbalance_mesh: Vec<f64>,
    pub minimum_mark_ticks: f64,
    pub maximum_mark_ticks: f64,
}

/// Unmarked physical channel intensity. The path weight integrates the mark
/// exactly once over the intersection of the sweep region and receipt bin.
fn channel_rate(
    g: &Generator,
    p: &mm_core::joint::shared::Shared<Parameters>,
    channel: usize,
) -> Result<Affine> {
    let d = g.dimension();
    let mut rate = constant(0.0, d);
    rate.nonlinear.push(Nonlinear::HawkesMark {
        weight: 1.0,
        // One allocation of the fitted parameters for every row of the model.
        parameters: p.clone(),
        // The queue-reactive baseline's features: 1 and the book's depth
        // imbalance (the fitted weights' order, `calibrate`).
        features: {
            let mut imbalance = constant(0.0, d);
            imbalance.coefficients[g.imbalance_axis()] = 1.0;
            let features = vec![constant(1.0, d), imbalance];
            if features.len() != p.channels[0].weights.len() {
                return Err("Hawkes baseline weights are not (constant, depth imbalance)".into());
            }
            features
        },
        memory_axes: vec![vec![g.buy_memory()], vec![g.sell_memory()]],
        channel,
        mark: None,
        context: MarkContext {
            bounds: vec![None; p.channels.len()],
        },
    });
    Ok(rate)
}
fn scaled(rate: &Affine, factor: f64) -> Affine {
    let mut out = rate.clone();
    out.intercept *= factor;
    for c in &mut out.coefficients {
        *c *= factor;
    }
    for term in &mut out.nonlinear {
        if let Nonlinear::HawkesMark { weight, .. } = term {
            *weight *= factor;
        }
    }
    out
}

/// The live orders of `side` in `mode`, by rank: (slot position in
/// `mode.sides`, state).
fn live(mode: &CatalogMode, side: i8) -> Vec<(usize, SideState)> {
    mode.sides
        .iter()
        .enumerate()
        .filter(|(_, (s, state))| *s == side && matches!(state, SideState::Order { .. }))
        .map(|(i, (_, state))| (i, *state))
        .collect()
}
use mm_core::joint::belief_qvi::{CommandActivationBinding, CommandEffect};

fn seed_catalog(g: &Generator) -> Result<Catalog> {
    let joint = g
        .joint
        .as_ref()
        .ok_or("joint generation contract missing")?;
    if joint.seed_catalog.is_empty() {
        return Err("explicit actual seed catalog missing".into());
    }
    let mut sides = vec![1; g.levels];
    sides.extend(vec![-1; g.levels]);
    let catalog = Catalog {
        sides,
        order_lots: g.order_lots.clone(),
        reference_maker_lot_range: g.sizing.as_ref().and_then(|sizing| sizing.reference_lot_range),
        minimum_inventory_lots: -g.maximum_inventory_lots,
        maximum_inventory_lots: g.maximum_inventory_lots,
        structured_modes: joint.seed_catalog.clone(),
        derived: Default::default(),
    };
    catalog.modes(g.contract.units().lot)?;
    Ok(catalog)
}
fn affine_axis(g: &Generator, axis: usize) -> Affine {
    let mut a = constant(0.0, g.dimension());
    a.coefficients[axis] = 1.0;
    a
}
fn mode_state(mode: &CatalogMode) -> CatalogState {
    mm_core::joint::parametric::catalog_mode_state(mode)
}
fn order_slot(state: &CatalogState, order: &CatalogOrderRef) -> Option<usize> {
    mm_core::joint::parametric::catalog_order_slot(state, order)
}
/// A price the generated model carries for an order or a command: the value
/// of one state axis plus a fixed offset in ticks. It is the affine form
/// with coefficient 1 on `axis` and intercept `offset`, held without its
/// dense coefficient vector: a reachable graph has one per slot and command
/// of every drafted transition.
#[derive(Debug, Clone, Copy, PartialEq)]
struct AxisPrice {
    axis: usize,
    offset: f64,
}
impl AxisPrice {
    fn of(axis: usize) -> Self {
        Self { axis, offset: 0.0 }
    }
}
#[derive(Clone)]
struct Transition {
    state: CatalogState,
    slots: Vec<Option<usize>>,
    commands: Vec<Option<usize>>,
    order_prices: Vec<Option<AxisPrice>>,
    command_prices: Vec<Option<AxisPrice>>,
    source_price_axes: Vec<usize>,
}
impl Transition {
    fn new(g: &Generator, mode: &CatalogMode) -> Self {
        let mut prices = vec![None; mode.sides.len()];
        for side in [1, -1] {
            for (rank, (slot, _)) in live(mode, side).iter().enumerate() {
                prices[*slot] = Some(AxisPrice::of(g.price_axis(side, rank)));
            }
        }
        Self {
            source_price_axes: prices
                .iter()
                .filter_map(Option::as_ref)
                .map(|price| price.axis)
                .chain(
                    mode.commands
                        .iter()
                        .enumerate()
                        .filter_map(|(i, c)| c.action.has_price().then_some(g.command_axis(i))),
                )
                .collect(),
            state: mode_state(mode),
            slots: (0..mode.sides.len())
                .map(|i| matches!(mode.sides[i].1, SideState::Order { .. }).then_some(i))
                .collect(),
            commands: (0..mode.commands.len()).map(Some).collect(),
            order_prices: prices,
            command_prices: mode
                .commands
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    c.action
                        .has_price()
                        .then(|| AxisPrice::of(g.command_axis(i)))
                })
                .collect(),
        }
    }
    fn mutate(
        &mut self,
        f: impl FnOnce(&mut mm_core::joint::parametric::CatalogTransport) -> Result<()>,
    ) -> Result<()> {
        use mm_core::joint::parametric::{CatalogPriceSource, CatalogTransport};
        let mode = CatalogMode {
            name: String::new(),
            signature: String::new(),
            inventory_lots: self.state.inventory_lots,
            sides: self.state.sides.clone(),
            commands: self.state.commands.clone(),
        };
        let mut transport = CatalogTransport::from_mode(&mode);
        f(&mut transport)?;
        let resolve = |source: Option<CatalogPriceSource>| {
            source.and_then(|source| match source {
                CatalogPriceSource::OrderSlot(index) => {
                    self.order_prices.get(index).copied().flatten()
                }
                CatalogPriceSource::Command(index) => {
                    self.command_prices.get(index).copied().flatten()
                }
                CatalogPriceSource::NewCommand(_) => None,
            })
        };
        let order_prices = transport
            .order_price_sources
            .iter()
            .map(|source| resolve(*source))
            .collect();
        let command_prices = transport
            .command_price_sources
            .iter()
            .map(|source| resolve(*source))
            .collect();
        self.order_prices = order_prices;
        self.command_prices = command_prices;
        self.slots = transport
            .destination_slots
            .iter()
            .map(|from| from.and_then(|i| self.slots[i]))
            .collect();
        self.commands = transport
            .destination_commands
            .iter()
            .map(|from| from.and_then(|i| self.commands[i]))
            .collect();
        self.state = transport.state;
        Ok(())
    }
    fn remove_order(&mut self, slot: usize) -> Result<()> {
        self.mutate(|transport| transport.remove_order(slot))
    }
    fn normalize(&mut self) {
        self.mutate(|transport| {
            transport.normalize();
            Ok(())
        })
        .expect("normalization has no failure branch");
    }
    fn set_status(&mut self, index: usize, status: CommandStatus) -> Result<()> {
        self.mutate(|transport| transport.set_status(index, status))
    }
    fn prepare(&mut self, index: usize) -> Result<()> {
        self.mutate(|transport| transport.prepare(index))
    }
    fn confirm(&mut self, index: usize) -> Result<()> {
        self.mutate(|transport| transport.confirm(index))
    }
    fn abandon(&mut self, index: usize) -> Result<()> {
        self.mutate(|transport| transport.abandon(index))
    }
    fn reject(&mut self, index: usize) -> Result<()> {
        self.mutate(|transport| transport.reject(index))
    }
    fn reset(&self, g: &Generator, destination: usize) -> Reset {
        let d = g.dimension();
        let mut reset = identity(destination, d);
        reset.couplings = vec![vec![0.0; d]; d];
        for axis in &self.source_price_axes {
            reset.scale[*axis] = 0.0;
        }
        let mut assign = |axis: usize, value: Option<&AxisPrice>| {
            let Some(value) = value else { return };
            reset.scale[axis] = 0.0;
            reset.shift[axis] = value.offset;
            let mut coupling = vec![0.0; d];
            coupling[value.axis] = 1.0;
            reset.couplings[axis] = coupling;
        };
        for side in [1, -1] {
            for (rank, (slot, _)) in self
                .state
                .sides
                .iter()
                .enumerate()
                .filter(|(_, (s, _))| *s == side)
                .enumerate()
            {
                assign(g.price_axis(side, rank), self.order_prices[slot].as_ref());
            }
        }
        for i in 0..g.maximum_commands {
            assign(
                g.command_axis(i),
                self.command_prices.get(i).and_then(Option::as_ref),
            );
        }
        reset
    }
}
#[derive(Clone)]
struct ActionDraft {
    id: String,
    commands: Vec<TemplateCommand>,
    transition: Transition,
    destination: usize,
}
#[derive(Clone)]
struct ProgressDraft {
    label: String,
    transition: Transition,
    destination: usize,
    rates: Vec<f64>,
    guard: Vec<(usize, CommandEffect)>,
}
#[derive(Clone)]
struct LocalDraft {
    command: usize,
    status: CommandStatus,
    transition: Transition,
    destination: usize,
}
#[derive(Clone)]
struct PhysicalDraft {
    label: String,
    base: String,
    channel: usize,
    sweep: Option<mm_core::joint::belief_qvi::SweepQuantity>,
    transition: Transition,
    destination: usize,
    guard: Vec<(usize, CommandEffect)>,
    priority: Vec<usize>,
    fills: Vec<(usize, i64, Option<usize>)>,
    probabilities: Vec<f64>,
    ioc: Option<(usize, usize, ReduceOutcome)>,
    amend_cancel: Option<(usize, usize)>,
    price_guard: Vec<mm_core::joint::belief_qvi::JointPriceGuard>,
}
/// The closure of the execution catalog: every reachable mode, in the
/// order discovered. A mode's transitions are not kept: `drafts` derives
/// them again, in the same order and with the same destinations, when the
/// program is written, so the graph never holds every mode's drafts at once.
struct ReachableGraph {
    catalog: Catalog,
    modes: Vec<CatalogMode>,
    ids: BTreeMap<String, usize>,
    seed_map: Vec<usize>,
    /// Drafts of every mode by kind (actions, progress, physical, local),
    /// counted as the closure ran.
    drafted: [usize; 4],
}
/// The transitions of one mode of a [`ReachableGraph`].
struct ModeDrafts {
    actions: Vec<ActionDraft>,
    progress: Vec<ProgressDraft>,
    physical: Vec<PhysicalDraft>,
    local: Vec<LocalDraft>,
}
impl ReachableGraph {
    fn id(&self, lot: i64, state: &CatalogState) -> Result<usize> {
        let mode = self.catalog.derive_mode(lot, state)?;
        self.ids
            .get(&mode.signature)
            .copied()
            .ok_or_else(|| "reachable graph: a transition leaves the closure".to_string())
    }
    /// The drafts the closure drew from mode `index`, with destinations.
    fn drafts(&self, g: &Generator, index: usize) -> Result<ModeDrafts> {
        let lot = g.contract.units().lot;
        let mode = &self.modes[index];
        let mut out = ModeDrafts {
            actions: action_drafts(g, &self.catalog, mode)?,
            progress: progress_drafts(g, mode)?,
            physical: physical_drafts(g, mode)?,
            local: local_drafts(g, mode)?,
        };
        for item in &mut out.local {
            item.destination = self.id(lot, &item.transition.state)?;
        }
        for item in &mut out.actions {
            item.destination = self.id(lot, &item.transition.state)?;
        }
        for item in &mut out.progress {
            item.destination = self.id(lot, &item.transition.state)?;
        }
        for item in &mut out.physical {
            item.destination = self.id(lot, &item.transition.state)?;
        }
        Ok(out)
    }
}
fn bounded_push<T>(out: &mut Vec<T>, item: T, maximum: usize, kind: &str) -> Result<()> {
    if out.len() >= maximum {
        return Err(format!(
            "{kind} capacity {maximum} exceeded; full supported domain was not truncated"
        ));
    }
    out.push(item);
    Ok(())
}
fn action_drafts(g: &Generator, catalog: &Catalog, mode: &CatalogMode) -> Result<Vec<ActionDraft>> {
    let joint = g
        .joint
        .as_ref()
        .ok_or("joint generation contract missing")?;
    let available = g
        .maximum_commands
        .checked_sub(mode.commands.len())
        .ok_or("seed unresolved command capacity exceeded")?;
    if available == 0
        || mode
            .commands
            .iter()
            .any(|command| command.status == CommandStatus::Unknown)
    {
        return Ok(vec![]);
    }
    let cmd = |action| TemplateCommand {
        after_ack: vec![],
        action,
        wealth_links: vec![],
    };
    let prices = |side| {
        g.post_offsets
            .iter()
            .map(move |offset| Price {
                axis: g.best_price_axis(side),
                offset_ticks: i64::from(side) * offset,
            })
    };
    // Each candidate carries its actual dispatch order and explicit ACK
    // dependencies. Independent command activation and receipt races remain
    // on the physical graph, including every member of a cancel bundle.
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut add_plan = |commands: Vec<TemplateCommand>| -> Result<()> {
        if commands.len() > available {
            return Ok(());
        }
        let key = fingerprint(&commands)?;
        if !seen.insert(key.clone()) {
            return Ok(());
        }
        let state = match catalog.after(mode, &commands) {
            Ok(state) => state,
            // Not an action of this mode: the catalog refuses it here. A
            // reduce-only order that with the same side's outstanding orders
            // could sell (buy) more than the confirmed position, or one with
            // an order on the other side, is such a plan; disposal g still
            // requires a reduce every inventory mode can execute.
            Err(error)
                if error.contains("no empty slot")
                    || error.contains("beyond the execution catalog inventory")
                    || error.contains("combined same-side orders")
                    || error.contains("reduce template can cross confirmed inventory")
                    || error.contains("reduce template is outside confirmed inventory support")
                    || error.contains("amended reduce-only order can exceed confirmed inventory") =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let mut transition = Transition::new(g, mode);
        transition.state = state;
        for (index, command) in commands.iter().enumerate() {
            let absolute = mode.commands.len() + index;
            let price = match &command.action {
                TemplateAction::Post { price, .. }
                | TemplateAction::Amend { price, .. }
                | TemplateAction::Reduce { price, .. } => Some(AxisPrice {
                    axis: price.axis,
                    offset: price.offset_ticks as f64,
                }),
                _ => None,
            };
            transition.commands.push(None);
            transition.command_prices.push(price.clone());
            if let Some(slot) = order_slot(
                &transition.state,
                transition.state.commands[absolute].action.order(),
            ) {
                if matches!(
                    command.action,
                    TemplateAction::Post { .. } | TemplateAction::Reduce { .. }
                ) && command.after_ack.is_empty()
                {
                    transition.slots[slot] = None;
                    transition.order_prices[slot] = price;
                }
            }
        }
        transition.normalize();
        bounded_push(
            &mut out,
            ActionDraft {
                id: format!("joint-{}", &key[..24]),
                commands,
                transition,
                destination: 0,
            },
            joint.options.maximum_actions,
            "joint action",
        )
    };
    let mut quote_cancels = Vec::new();
    let mut all_cancels = Vec::new();
    for side in [1, -1] {
        let orders = live(mode, side);
        for (rank, (_, state)) in orders.iter().enumerate() {
            let SideState::Order {
                filled_lots,
                pending: OrderPending::Resting,
                reduce_only,
                ..
            } = state
            else {
                continue;
            };
            let slot = Slot { side, index: rank };
            let cancel = cmd(TemplateAction::Cancel { slot: slot.clone() });
            all_cancels.push(cancel.clone());
            add_plan(vec![cancel.clone()])?;
            if !reduce_only {
                quote_cancels.push(cancel.clone());
                for lots in g.maker_lots() {
                    for price in prices(side) {
                        if *lots > *filled_lots {
                            add_plan(vec![cmd(TemplateAction::Amend {
                                slot: slot.clone(),
                                price: price.clone(),
                                total_lots: *lots,
                            })])?;
                        }
                        let mut post = cmd(TemplateAction::Post {
                            side,
                            price: price.clone(),
                            lots: *lots,
                        });
                        post.after_ack = vec![0];
                        add_plan(vec![cancel.clone(), post])?;
                        if orders.len() < g.levels {
                            add_plan(vec![
                                cmd(TemplateAction::Post {
                                    side,
                                    price,
                                    lots: *lots,
                                }),
                                cancel.clone(),
                            ])?;
                        }
                    }
                }
                // A replacement can change side. The cancellation and new
                // passive order share a genuine acknowledgement dependency;
                // the existing catalog transports it as a waiting command.
                for lots in g.maker_lots() {
                    for price in prices(-side) {
                        let mut opposite = cmd(TemplateAction::Post {
                            side: -side,
                            price,
                            lots: *lots,
                        });
                        if live(mode, -side).len() < g.levels {
                            add_plan(vec![opposite.clone(), cancel.clone()])?;
                        }
                        opposite.after_ack = vec![0];
                        add_plan(vec![cancel.clone(), opposite])?;
                    }
                }
                for lots in g.maker_lots() {
                    if *lots > *filled_lots {
                        add_plan(vec![cmd(TemplateAction::Amend {
                            slot: slot.clone(),
                            price: Price {
                                axis: g.price_axis(side, rank),
                                offset_ticks: 0,
                            },
                            total_lots: *lots,
                        })])?;
                    }
                }
            }
            // Protective IOC can be queued behind this actual cancellation
            // even when all current slots are occupied. Its outcome law still
            // comes exclusively from identified ReduceScope entries.
            if let Some(reduce) = &joint.reduce {
                for scope in reduce
                    .scopes
                    .iter()
                    .filter(|scope| scope.inventory_lots == mode.inventory_lots)
                {
                    let mut reduce_command = cmd(TemplateAction::Reduce {
                        side: scope.side,
                        lots: scope.order_lots,
                        price: Price {
                            axis: g.best_price_axis(scope.side),
                            offset_ticks: i64::from(scope.side) * g.reduce_cross_ticks,
                        },
                    });
                    reduce_command.after_ack = vec![0];
                    add_plan(vec![cancel.clone(), reduce_command])?;
                }
            }
        }
        if orders.len() < g.levels {
            // One post always takes the next actual rank on its side.
            for lots in g.maker_lots() {
                for price in prices(side) {
                    add_plan(vec![cmd(TemplateAction::Post {
                        side,
                        price,
                        lots: *lots,
                    })])?;
                }
            }
            if let Some(reduce) = &joint.reduce {
                for scope in reduce.scopes.iter().filter(|scope| {
                    scope.inventory_lots == mode.inventory_lots && scope.side == side
                }) {
                    add_plan(vec![cmd(TemplateAction::Reduce {
                        side,
                        lots: scope.order_lots,
                        price: Price {
                            axis: g.best_price_axis(side),
                            offset_ticks: i64::from(side) * g.reduce_cross_ticks,
                        },
                    })])?;
                }
            }
        }
    }
    // Fixed g uses the largest executable passive cancellation prefix. Also
    // retain the corresponding prefix including resting reduce-only orders.
    for mut cancels in [quote_cancels, all_cancels] {
        cancels.truncate(available);
        if cancels.len() > 1 {
            add_plan(cancels)?;
        }
    }
    Ok(out)
}
fn local_drafts(g: &Generator, mode: &CatalogMode) -> Result<Vec<LocalDraft>> {
    let mut out = Vec::new();
    for (command, intent) in mode.commands.iter().enumerate() {
        if matches!(
            intent.status,
            CommandStatus::Waiting | CommandStatus::Prepared
        ) {
            let mut transition = Transition::new(g, mode);
            transition.abandon(command)?;
            out.push(LocalDraft {
                command,
                status: CommandStatus::Abandoned,
                transition,
                destination: 0,
            });
        }
        let mut transition = Transition::new(g, mode);
        let status = match intent.status {
            CommandStatus::Waiting if intent.after_ack.is_empty() => {
                transition.prepare(command)?;
                CommandStatus::Prepared
            }
            CommandStatus::Prepared => {
                transition.set_status(command, CommandStatus::Attempted)?;
                CommandStatus::Attempted
            }
            CommandStatus::Attempted => {
                transition.set_status(command, CommandStatus::Unknown)?;
                CommandStatus::Unknown
            }
            _ => continue,
        };
        transition.normalize();
        out.push(LocalDraft {
            command,
            status,
            transition,
            destination: 0,
        });
    }
    Ok(out)
}
fn amend_price_guard(
    g: &Generator,
    command: usize,
    crosses: bool,
) -> mm_core::joint::belief_qvi::JointPriceGuard {
    mm_core::joint::belief_qvi::JointPriceGuard::CommandCrossesBook {
        command,
        best_bid_axis: g.best_price_axis(1),
        best_ask_axis: g.best_price_axis(-1),
        crosses,
    }
}
fn amendment_below_physical_fills(mode: &CatalogMode, command: &CatalogCommand) -> bool {
    let CatalogCommandAction::Amend { total_lots, .. } = command.action else {
        return false;
    };
    order_slot(&mode_state(mode), command.action.order()).is_some_and(|slot| {
        matches!(mode.sides[slot].1, SideState::Order { filled_lots, .. } if total_lots <= filled_lots)
    })
}
fn progress_drafts(g: &Generator, mode: &CatalogMode) -> Result<Vec<ProgressDraft>> {
    let mut out = Vec::new();
    let joint = g.joint.as_ref().ok_or("joint generation contract absent")?;
    for (index, command) in mode.commands.iter().enumerate() {
        if !matches!(
            command.status,
            CommandStatus::Attempted | CommandStatus::Unknown
        ) || matches!(command.action, CatalogCommandAction::Reduce { .. })
        {
            continue;
        }
        let terminal_target = matches!(command.action.order(), CatalogOrderRef::Absent { .. })
            && matches!(
                command.action,
                CatalogCommandAction::Cancel { .. } | CatalogCommandAction::Amend { .. }
            );
        let filled_amend = amendment_below_physical_fills(mode, command);
        if filled_amend {
            // Binance terminates this amendment's old order at physical effect;
            // its completion event, not a rejection, owns the eventual receipt.
            continue;
        }
        if terminal_target {
            let law = joint.terminal_target_receipts.as_ref().ok_or("NotIdentified: reachable terminal-target request lacks an explicit rejection receipt law")?;
            let rates = if matches!(command.action, CatalogCommandAction::Cancel { .. }) {
                law.cancel_rejection_rates_per_theta.clone()
            } else {
                law.amend_rejection_rates_per_theta.clone()
            };
            let mut transition = Transition::new(g, mode);
            transition.reject(index)?;
            out.push(ProgressDraft {
                label: format!("rejected-{index}"),
                transition,
                destination: 0,
                rates,
                guard: vec![(index, CommandEffect::NotEffective)],
            });
            let mut success = Transition::new(g, mode);
            success.confirm(index)?;
            out.push(ProgressDraft {
                label: format!("receipt-{index}"),
                transition: success,
                destination: 0,
                rates: g
                    .hypotheses
                    .iter()
                    .map(|theta| 1.0 / (g.receipt_seconds * theta.delay_multiplier))
                    .collect(),
                guard: vec![(index, CommandEffect::Effective)],
            });
        } else {
            let mut transition = Transition::new(g, mode);
            transition.confirm(index)?;
            out.push(ProgressDraft {
                label: format!("receipt-{index}"),
                transition,
                destination: 0,
                rates: g
                    .hypotheses
                    .iter()
                    .map(|theta| 1.0 / (g.receipt_seconds * theta.delay_multiplier))
                    .collect(),
                guard: vec![(index, CommandEffect::Effective)],
            });
        }
    }
    Ok(out)
}
/// Internal closure for a known request targeting an order that completed
/// physically before its notification. These states expose no extra actions.
fn visit_terminal_targets(
    g: &Generator,
    mode: &CatalogMode,
    mut visit: impl FnMut(CatalogState) -> Result<()>,
) -> Result<()> {
    let joint = g.joint.as_ref().ok_or("joint generation contract absent")?;
    if mode.commands.len() >= g.maximum_commands {
        return Ok(());
    }
    let absent = mode
        .commands
        .iter()
        .filter_map(|c| match c.action.order() {
            CatalogOrderRef::Absent { index } => Some(index + 1),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let mut visited = 0;
    let mut emit = |commands: &[CatalogCommand]| -> Result<()> {
        if visited >= joint.options.maximum_actions {
            return Err("terminal-target closure exceeds construction capacity".into());
        }
        let mut transport = CatalogTransport::from_mode(mode);
        transport.append_commands(commands)?;
        visited += 1;
        visit(transport.state)
    };
    for side in [1, -1] {
        for (rank, (slot, _)) in live(mode, side).iter().enumerate() {
            let SideState::Order {
                filled_lots,
                pending: OrderPending::Resting,
                ..
            } = mode.sides[*slot].1
            else {
                continue;
            };
            for total_lots in g
                .maker_lots()
                .copied()
                .filter(|total| *total <= filled_lots)
            {
                let command = CatalogCommand {
                    action: CatalogCommandAction::Amend {
                        order: CatalogOrderRef::Active { side, index: rank },
                        side,
                        generation_offset: 0,
                        new_generation_offset: 1,
                        total_lots,
                    },
                    status: CommandStatus::Prepared,
                    after_ack: vec![],
                };
                emit(&[command])?;
            }
        }
        if joint.terminal_target_receipts.is_none() {
            continue;
        }
        for target in 0..=absent {
            let order = CatalogOrderRef::Absent { index: target };
            if mode
                .commands
                .iter()
                .any(|command| command.action.order() == &order && command.action.side() != side)
            {
                continue;
            }
            let cancel = CatalogCommand {
                action: CatalogCommandAction::Cancel {
                    order: order.clone(),
                    side,
                    generation_offset: 0,
                },
                status: CommandStatus::Prepared,
                after_ack: vec![],
            };
            emit(std::slice::from_ref(&cancel))?;
            for lots in g.maker_lots() {
                emit(&[CatalogCommand {
                    action: CatalogCommandAction::Amend {
                        order: order.clone(),
                        side,
                        generation_offset: 0,
                        new_generation_offset: 1,
                        total_lots: *lots,
                    },
                    status: CommandStatus::Prepared,
                    after_ack: vec![],
                }])?;
                if mode.commands.len() + 2 <= g.maximum_commands {
                    emit(&[
                        cancel.clone(),
                        CatalogCommand {
                            action: CatalogCommandAction::Post {
                                order: CatalogOrderRef::Absent {
                                    index: absent + usize::from(target == absent),
                                },
                                side,
                                lots: *lots,
                            },
                            status: CommandStatus::Waiting,
                            after_ack: vec![mode.commands.len()],
                        },
                    ])?;
                }
            }
        }
    }
    Ok(())
}
/// Enumerate each feasible price/time priority region with one working row.
/// Its order matches walking the source slots in order at each rank.
fn visit_priorities(
    slots: &[usize],
    maximum: usize,
    mut visit: impl FnMut(&[usize]) -> Result<()>,
) -> Result<()> {
    let mut regions = 1usize;
    for rank in 2..=slots.len() {
        regions = regions.checked_mul(rank).ok_or("physical priority region count overflow")?;
        if regions > maximum {
            return Err("physical priority regions exceed construction capacity".into());
        }
    }
    if regions > maximum {
        return Err("physical priority regions exceed construction capacity".into());
    }
    let mut indices: Vec<_> = (0..slots.len()).collect();
    let mut priority = slots.to_vec();
    loop {
        visit(&priority)?;
        let Some(pivot) = indices.windows(2).rposition(|pair| pair[0] < pair[1]) else {
            return Ok(());
        };
        let swap = (pivot + 1..indices.len()).rev().find(|&i| indices[i] > indices[pivot])
            .ok_or("physical priority successor absent")?;
        indices.swap(pivot, swap);
        indices[pivot + 1..].reverse();
        for (slot, &index) in priority.iter_mut().zip(&indices) {
            *slot = slots[index];
        }
    }
}
fn physical_quantity(
    mode: &CatalogMode,
    slot: usize,
    guard: &[(usize, CommandEffect)],
) -> Result<(i64, Option<usize>)> {
    let SideState::Order {
        total_lots,
        filled_lots,
        pending,
        ..
    } = mode.sides[slot].1
    else {
        return Ok((0, None));
    };
    let command = mode.commands.iter().enumerate().find(|(_, c)| {
        c.status != CommandStatus::Waiting
            && order_slot(&mode_state(mode), c.action.order()) == Some(slot)
    });
    let effective = command.is_some_and(|(i, _)| guard.contains(&(i, CommandEffect::Effective)));
    let (total, result) = match pending {
        OrderPending::Place(CommandStatus::Attempted | CommandStatus::Unknown) if effective => {
            (total_lots, None)
        }
        OrderPending::Place(_) | OrderPending::Reduce(_) => (0, None),
        OrderPending::Cancel(CommandStatus::Attempted | CommandStatus::Unknown) if effective => {
            (0, None)
        }
        OrderPending::Amend { new_total_lots, .. } if effective => {
            (new_total_lots, command.map(|(i, _)| i))
        }
        _ => (total_lots, None),
    };
    Ok(((total - filled_lots).max(0), result))
}
fn completion_binding(
    g: &Generator,
    event: &PhysicalDraft,
) -> Result<Option<mm_core::joint::belief_qvi::CommandCompletionBinding>> {
    let joint = g
        .joint
        .as_ref()
        .ok_or("joint generation contract missing")?;
    if let Some((command, slot)) = event.amend_cancel {
        let cancellation = joint
            .amend_cancellation
            .as_ref()
            .ok_or("amend cancellation draft lacks its identified receipt law")?;
        return Ok(Some(mm_core::joint::belief_qvi::CommandCompletionBinding {
            kind: mm_core::joint::belief_qvi::CommandCompletionKind::AmendCancelled,
            source_slot: slot,
            source_command: Some(command),
            label: cancellation.receipt_label.clone(),
            arrival_policy: cancellation.arrival_policy,
            rates_per_second: cancellation.receipt_rates_per_second.clone(),
            fill_probability: cancellation
                .receipt_rates_per_second
                .iter()
                .map(|row| vec![0.0; row.len()])
                .collect(),
        }));
    }
    Ok(event.ioc.as_ref().map(|(command, slot, outcome)| {
        mm_core::joint::belief_qvi::CommandCompletionBinding {
            kind: mm_core::joint::belief_qvi::CommandCompletionKind::Reduce,
            source_slot: *slot,
            source_command: Some(*command),
            label: outcome.receipt_label.clone(),
            arrival_policy: outcome.arrival_policy,
            rates_per_second: outcome.receipt_rates_per_second.clone(),
            fill_probability: outcome.fill_probability.clone(),
        }
    }))
}
fn amend_cancellation_drafts(g: &Generator, mode: &CatalogMode) -> Result<Vec<PhysicalDraft>> {
    let joint = g
        .joint
        .as_ref()
        .ok_or("joint generation contract missing")?;
    let limit = joint.options.maximum_outcomes;
    let mut out = Vec::new();
    for (command, intent) in mode.commands.iter().enumerate() {
        if !matches!(
            intent.status,
            CommandStatus::Attempted | CommandStatus::Unknown
        ) || !matches!(intent.action, CatalogCommandAction::Amend { .. })
        {
            continue;
        }
        let Some(slot) = order_slot(&mode_state(mode), intent.action.order()) else {
            continue;
        };
        let cancellation = joint.amend_cancellation.as_ref()
            .ok_or("NotIdentified: reachable amendment requires explicit physical effect and cancellation receipt law")?;
        let phases = joint
            .delivery
            .hypotheses
            .first()
            .ok_or("amend cancellation delivery phases absent")?
            .initial
            .len();
        cancellation.validate(g.hidden(), phases)?;
        let quantity_trigger = amendment_below_physical_fills(mode, intent);
        let mut transition = Transition::new(g, mode);
        transition.remove_order(slot)?;
        transition.normalize();
        bounded_push(
            &mut out,
            PhysicalDraft {
                label: format!(
                    "amend-cancelled-{command}-{}",
                    if quantity_trigger {
                        "quantity"
                    } else {
                        "crossing"
                    }
                ),
                base: String::new(),
                channel: 0,
                sweep: None,
                transition,
                destination: 0,
                guard: vec![(command, CommandEffect::NotEffective)],
                priority: vec![],
                fills: vec![],
                probabilities: cancellation.activation_rates_per_theta.clone(),
                ioc: None,
                amend_cancel: Some((command, slot)),
                price_guard: if quantity_trigger {
                    vec![]
                } else {
                    vec![amend_price_guard(g, command, true)]
                },
            },
            limit,
            "post-only amendment terminal outcomes",
        )?;
    }
    Ok(out)
}
/// Largest contiguous cell satisfying the declared error at the compiled
/// lower-end jump. Try the unbounded remainder first; finite cuts use
/// monotonicity, not iteration over every possible exchange quantity.
fn sweep_cell_end(
    channel: &mm_core::joint::hawkes::Channel,
    beta: f64,
    lo: i64,
    hi: Option<i64>,
    tolerance: f64,
) -> Result<Option<i64>> {
    let shift = beta * channel.excitation_strength(lo)?;
    let fits =
        |end| -> Result<bool> { Ok(channel.excitation_error(lo, end, beta, shift)? <= tolerance) };
    if fits(hi)? {
        return Ok(hi);
    }
    if !fits(Some(lo))? {
        return Err("sweep jump tolerance below singleton floating point enclosure".into());
    }
    let mut left = lo;
    let mut right = hi.unwrap_or(i64::MAX);
    while left < right {
        let width = right - left;
        let mid = left + width / 2 + width % 2;
        if fits(Some(mid))? {
            left = mid;
        } else {
            right = mid - 1;
        }
    }
    Ok(Some(left))
}
fn physical_drafts(g: &Generator, mode: &CatalogMode) -> Result<Vec<PhysicalDraft>> {
    let joint = g
        .joint
        .as_ref()
        .ok_or("joint generation contract missing")?;
    let limit = joint.options.maximum_outcomes;
    let p = joint
        .physical_hawkes
        .as_ref()
        .ok_or("physical-time Hawkes not calibrated: run calibrate on exchange-time evidence")?;
    let mut out = Vec::new();
    for (channel, name, side) in [(0, "tb", -1), (1, "ts", 1)] {
        let relevant: Vec<_> = mode
            .commands
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.action.side() == side
                    && matches!(c.status, CommandStatus::Attempted | CommandStatus::Unknown)
                    && !matches!(c.action, CatalogCommandAction::Reduce { .. })
            })
            .map(|(i, _)| i)
            .collect();
        let regions = u32::try_from(relevant.len()).ok()
            .and_then(|bits| 1usize.checked_shl(bits))
            .filter(|regions| *regions <= limit)
            .ok_or("sparse command effect regions exceed construction capacity")?;
        let mut guard = Vec::with_capacity(relevant.len());
        let orders = live(mode, side);
        for region in 0..regions {
            guard.clear();
            guard.extend(relevant.iter().enumerate().map(|(index, &command)| {
                let bit = relevant.len() - 1 - index;
                let effect = if region & (1 << bit) == 0 {
                    CommandEffect::NotEffective
                } else {
                    CommandEffect::Effective
                };
                (command, effect)
            }));
            let mut eligible = Vec::new();
            for &(slot, _) in &orders {
                if physical_quantity(mode, slot, &guard)?.0 > 0 {
                    eligible.push(slot);
                }
            }
            visit_priorities(&eligible, limit, |priority| {
                // Distance cells of each eligible order behind its touch
                // (0, 1, ..., D−1 levels, then D or more): an aggressor
                // trade reaches an order only after the market volume
                // resting at the better price levels. One combination of
                // cells is enabled at any state (`OrderBehindTouch`), and
                // each carries its own complete partition of the trade size.
                let cells_per_order = g.depth_ahead_lots.len() + 1;
                let combinations = u32::try_from(priority.len())
                    .ok()
                    .and_then(|orders| cells_per_order.checked_pow(orders))
                    .filter(|n| *n <= limit)
                    .ok_or("order distance regions exceed construction capacity")?;
                for combination in 0..combinations {
                let mut cells = Vec::with_capacity(priority.len());
                let mut rest = combination;
                for _ in priority {
                    cells.push(rest % cells_per_order);
                    rest /= cells_per_order;
                }
                let depth_ahead = |cell: usize| -> i64 {
                    cell.checked_sub(1).map_or(0, |i| g.depth_ahead_lots[i])
                };
                let mut distance_guard = Vec::new();
                if cells_per_order > 1 {
                    for (slot, cell) in priority.iter().zip(&cells) {
                        let rank = live(mode, side)
                            .iter()
                            .position(|(s, _)| s == slot)
                            .ok_or("sweep order rank absent")?;
                        let (_, command) = physical_quantity(mode, *slot, &guard)?;
                        distance_guard.push(
                            mm_core::joint::belief_qvi::JointPriceGuard::OrderBehindTouch {
                                price_axis: command
                                    .map_or(g.price_axis(side, rank), |i| g.command_axis(i)),
                                best_axis: g.best_price_axis(side),
                                side,
                                lower_ticks: *cell as i64,
                                upper_ticks: (*cell + 1 < cells_per_order)
                                    .then_some(*cell as i64),
                            },
                        );
                    }
                }
                for bin in 0..=g.schema.trade_lots.len() {
                    let mut merged: BTreeMap<(Vec<i64>, i64, Option<i64>), Vec<f64>> =
                        BTreeMap::new();
                    for theta in 0..g.hidden() {
                        let under = g.under(&g.hypotheses[theta]);
                        let mut ahead = 0i64;
                        let mut reducible = (-i64::from(side) * mode.inventory_lots).max(0);
                        let mut starts = Vec::new();
                        for (rank, slot) in priority.iter().enumerate() {
                            let (mut quantity, _) = physical_quantity(mode, *slot, &guard)?;
                            if matches!(
                                mode.sides[*slot].1,
                                SideState::Order {
                                    reduce_only: true,
                                    ..
                                }
                            ) {
                                quantity = quantity.min(reducible);
                                reducible -= quantity;
                            }
                            starts.push((
                                under.queue_ahead_lots[rank]
                                    .checked_add(ahead)
                                    .and_then(|volume| volume.checked_add(depth_ahead(cells[rank])))
                                    .ok_or("queue volume overflow")?,
                                quantity,
                            ));
                            ahead = ahead
                                .checked_add(quantity)
                                .ok_or("own sweep volume overflow")?;
                        }
                        let edges = &g.schema.trade_lots;
                        let bin_lo = bin.checked_sub(1).map_or(1, |i| edges[i]);
                        let bin_hi = edges.get(bin).map(|edge| edge - 1);
                        // Only enumerate queue changes inside this receipt bin. A singleton
                        // lot bin has just one sweep, however large the resting order is.
                        let mut breaks = vec![bin_lo];
                        for &(ahead, quantity) in &starts {
                            if quantity == 0 {
                                continue;
                            }
                            let last = ahead
                                .checked_add(quantity)
                                .ok_or("sweep threshold overflow")?;
                            let hi = bin_hi.map_or(last, |v| v.min(last));
                            let first = ahead + 1; // quantity > 0 and last was checked
                            // bin_lo is already present; fill ranges follow FIFO and do
                            // not overlap. Enforce construction capacity before allocating.
                            let lo = first.max(bin_lo.saturating_add(1));
                            if lo <= hi {
                                let count = usize::try_from(hi - lo + 1)
                                    .map_err(|_| "sweep region count overflow")?;
                                if breaks.len().checked_add(count).is_none_or(|n| n > limit) {
                                    return Err(
                                        "physical sweep regions exceed construction capacity"
                                            .into(),
                                    );
                                }
                                breaks.extend(lo..=hi);
                            }
                        }
                        breaks.sort_unstable();
                        breaks.dedup();
                        for (i, from) in breaks.iter().enumerate() {
                            let hi = breaks.get(i + 1).map(|next| next - 1).or(bin_hi);
                            let mut lo = *from;
                            loop {
                                let end = sweep_cell_end(
                                    &p.channels[channel],
                                    p.beta[0],
                                    lo,
                                    hi,
                                    joint.maximum_sweep_jump_error,
                                )?;
                                let probability = p.channels[channel]
                                    .marks
                                    .quantity_interval_mass(0, lo, end)?;
                                if probability > 0.0 {
                                    let fills = starts
                                        .iter()
                                        .map(|(ahead, quantity)| {
                                            (*from - *ahead).clamp(0, *quantity)
                                        })
                                        .collect();
                                    merged
                                        .entry((fills, lo, end))
                                        .or_insert_with(|| vec![0.0; g.hidden()])[theta] =
                                        probability;
                                    if merged.len() > limit {
                                        return Err(
                                            "sweep memory resolution exceeds physical row capacity"
                                                .into(),
                                        );
                                    }
                                }
                                if end == hi {
                                    break;
                                }
                                lo = end
                                    .and_then(|q| q.checked_add(1))
                                    .ok_or("cannot represent tail excitation partition")?;
                            }
                        }
                    }
                    for ((fills, lower, upper), probabilities) in merged {
                        let mut transition = Transition::new(g, mode);
                        let mut legs = Vec::new();
                        let mut removals = Vec::new();
                        for (rank, filled) in fills.iter().enumerate() {
                            if *filled == 0 {
                                continue;
                            }
                            let slot = priority[rank];
                            let (quantity, command) = physical_quantity(mode, slot, &guard)?;
                            legs.push((slot, *filled, command));
                            transition.state.inventory_lots = transition
                                .state
                                .inventory_lots
                                .checked_add(i64::from(side) * filled)
                                .ok_or("fill inventory overflow")?;
                            if *filled == quantity {
                                removals.push(slot);
                            } else if let SideState::Order { filled_lots, .. } =
                                &mut transition.state.sides[slot].1
                            {
                                *filled_lots += filled;
                            }
                        }
                        for slot in removals {
                            transition.remove_order(slot)?;
                        }
                        transition.normalize();
                        let base = format!("{name}:v{bin}");
                        // Without distance cells the label is the one every
                        // earlier release of this mandate carries.
                        let label = format!(
                            "{base}:physical:{}",
                            if cells_per_order > 1 {
                                fingerprint(&(&guard, &priority, &fills, lower, upper, &cells))?
                            } else {
                                fingerprint(&(&guard, &priority, &fills, lower, upper))?
                            }
                            .get(..24)
                            .ok_or("physical label fingerprint too short")?
                        );
                        bounded_push(
                            &mut out,
                            PhysicalDraft {
                                label,
                                base,
                                channel,
                                sweep: Some(mm_core::joint::belief_qvi::SweepQuantity {
                                    channel,
                                    side: -side,
                                    lower,
                                    upper,
                                }),
                                transition,
                                destination: 0,
                                guard: guard.clone(),
                                priority: priority.to_vec(),
                                fills: legs,
                                probabilities,
                                ioc: None,
                                amend_cancel: None,
                                price_guard: distance_guard.clone(),
                            },
                            limit,
                            "physical sweep outcomes",
                        )?;
                    }
                }
                }
                Ok(())
            })?;
        }
    }
    for event in amend_cancellation_drafts(g, mode)? {
        bounded_push(&mut out, event, limit, "joint physical outcomes")?;
    }
    if let Some(reduce) = &joint.reduce {
        for (command, intent) in mode.commands.iter().enumerate() {
            if !matches!(
                intent.status,
                CommandStatus::Attempted | CommandStatus::Unknown
            ) {
                continue;
            }
            let CatalogCommandAction::Reduce {
                side, lots, order, ..
            } = &intent.action
            else {
                continue;
            };
            let Some(slot) = order_slot(&mode_state(mode), order) else {
                continue;
            };
            let scope = reduce
                .scopes
                .iter()
                .find(|scope| {
                    scope.inventory_lots == mode.inventory_lots
                        && scope.side == *side
                        && scope.order_lots == *lots
                })
                .ok_or("active IOC physical inventory has no identified outcome law")?;
            for outcome in &scope.outcomes {
                let mut transition = Transition::new(g, mode);
                transition.state.inventory_lots = mode
                    .inventory_lots
                    .checked_add(i64::from(*side) * outcome.filled_lots)
                    .ok_or("IOC inventory overflow")?;
                transition.remove_order(slot)?;
                transition.normalize();
                bounded_push(
                    &mut out,
                    PhysicalDraft {
                        label: format!("ioc-{command}-{}", outcome.id),
                        base: outcome.public_label.clone().unwrap_or_default(),
                        channel: 0,
                        sweep: None,
                        transition,
                        destination: 0,
                        guard: vec![(command, CommandEffect::Effective)],
                        priority: vec![],
                        fills: if outcome.filled_lots > 0 {
                            vec![(slot, outcome.filled_lots, Some(command))]
                        } else {
                            vec![]
                        },
                        probabilities: outcome.intensity_per_second.clone(),
                        ioc: Some((command, slot, outcome.clone())),
                        amend_cancel: None,
                        price_guard: vec![],
                    },
                    limit,
                    "joint IOC outcomes",
                )?;
            }
        }
    }
    Ok(out)
}
fn build_graph(g: &Generator) -> Result<ReachableGraph> {
    let seed = seed_catalog(g)?;
    let joint = g
        .joint
        .as_ref()
        .ok_or("joint generation contract missing")?;
    let p = joint
        .physical_hawkes
        .as_ref()
        .ok_or("physical-time Hawkes missing")?;
    if !joint.maximum_sweep_jump_error.is_finite() || joint.maximum_sweep_jump_error <= 0.0 {
        return Err("invalid sweep jump tolerance".into());
    }
    if p.channels.len() != 2
        || p.beta.len() != 1
        || p.channels[0].kind != EventKind::ConsumeAsk
        || p.channels[1].kind != EventKind::ConsumeBid
    {
        return Err(
            "physical sweep requires buy/sell aggressor channels and one decay basis".into(),
        );
    }
    for c in &p.channels {
        c.marks.validate()?;
        if c.marks
            .bins
            .iter()
            .any(|b| b.offset != 0 && b.probability > 0.0)
            || c.marks.tail_offset != 0 && c.marks.tail_probability > 0.0
        {
            return Err("physical sweep lacks released nonzero-offset marks".into());
        }
    }
    let lot = g.contract.units().lot;
    seed.validate()?;
    let mut catalog = seed.clone();
    catalog.structured_modes.clear();
    let mut modes = Vec::new();
    let mut ids = BTreeMap::new();
    fn intern(
        catalog: &mut Catalog,
        modes: &mut Vec<CatalogMode>,
        ids: &mut BTreeMap<String, usize>,
        state: CatalogState,
        lot: i64,
        maximum: usize,
    ) -> Result<usize> {
        let mode = catalog.derive_mode(lot, &state)?;
        if let Some(id) = ids.get(&mode.signature) {
            return Ok(*id);
        }
        if modes.len() >= maximum {
            return Err(format!(
                "reachable catalog capacity {maximum} exceeded; closure incomplete"
            ));
        }
        let id = modes.len();
        ids.insert(mode.signature.clone(), id);
        catalog.structured_modes.push(state);
        modes.push(mode);
        Ok(id)
    }
    let mut seed_map = Vec::new();
    for state in seed.structured_modes {
        seed_map.push(intern(
            &mut catalog,
            &mut modes,
            &mut ids,
            state,
            lot,
            joint.options.maximum_states,
        )?);
    }
    let mut drafted = [0usize; 4];
    let mut origins = [0usize; 5];
    let mut by_commands = [0usize; 6];
    let mut index = 0;
    while index < modes.len() {
        let mode = modes[index].clone();
        let mut a = action_drafts(g, &catalog, &mode)?;
        let mut c = progress_drafts(g, &mode)?;
        let mut p = physical_drafts(g, &mode)?;
        let mut l = local_drafts(g, &mode)?;
        let mut before = modes.len();
        let mut found_by = |origin: usize, now: usize| {
            origins[origin] += now - before;
            before = now;
        };
        visit_terminal_targets(g, &mode, |state| {
            intern(
                &mut catalog,
                &mut modes,
                &mut ids,
                state,
                lot,
                joint.options.maximum_states,
            )?;
            Ok(())
        })?;
        found_by(0, modes.len());
        for item in &mut l {
            item.destination = intern(
                &mut catalog,
                &mut modes,
                &mut ids,
                item.transition.state.clone(),
                lot,
                joint.options.maximum_states,
            )?;
        }
        found_by(1, modes.len());
        for item in &mut a {
            item.destination = intern(
                &mut catalog,
                &mut modes,
                &mut ids,
                item.transition.state.clone(),
                lot,
                joint.options.maximum_states,
            )?;
        }
        found_by(2, modes.len());
        for item in &mut c {
            item.destination = intern(
                &mut catalog,
                &mut modes,
                &mut ids,
                item.transition.state.clone(),
                lot,
                joint.options.maximum_states,
            )?;
        }
        found_by(3, modes.len());
        for item in &mut p {
            item.destination = intern(
                &mut catalog,
                &mut modes,
                &mut ids,
                item.transition.state.clone(),
                lot,
                joint.options.maximum_states,
            )?;
            if let Some(command) = item
                .ioc
                .as_ref()
                .map(|(command, _, _)| *command)
                .or_else(|| item.amend_cancel.map(|(command, _)| command))
            {
                let mut acknowledged = item.transition.clone();
                acknowledged.confirm(command)?;
                intern(
                    &mut catalog,
                    &mut modes,
                    &mut ids,
                    acknowledged.state,
                    lot,
                    joint.options.maximum_states,
                )?;
            }
        }
        found_by(4, modes.len());
        by_commands[mode.commands.len().min(by_commands.len() - 1)] += 1;
        drafted[0] += a.len();
        drafted[1] += c.len();
        drafted[2] += p.len();
        drafted[3] += l.len();
        // Released here; `ReachableGraph::drafts` derives them again.
        drop((a, c, p, l));
        index += 1;
        {
            use mm_core::joint::build_stage::count;
            count("modes_found", modes.len());
            count("modes_expanded", index);
            count("actions", drafted[0]);
            count("progress_transitions", drafted[1]);
            count("physical_transitions", drafted[2]);
            count("local_transitions", drafted[3]);
            // Where each mode was first found, and the expanded modes by
            // the number of commands they carry.
            for (name, n) in [
                "found_by_terminal_target",
                "found_by_local",
                "found_by_action",
                "found_by_progress",
                "found_by_physical",
            ]
            .iter()
            .zip(origins)
            {
                count(name, n);
            }
            for (k, n) in by_commands.iter().enumerate() {
                count(&format!("expanded_with_{k}_commands"), *n);
            }
        }
    }
    Ok(ReachableGraph {
        catalog,
        modes,
        ids,
        seed_map,
        drafted,
    })
}

struct Built {
    program: Program,
    fill_labels: Vec<(String, usize)>,
}

/// The whole program for `g` under `law` (no gap laws; those depend on
/// the observation schema's signatures and are added by `calibrate`).
pub fn generate(g: &Generator, law: &MarketLaw, calibration_version: &str) -> Result<Program> {
    // Market-fit values (mark variance, imbalance law) are not part of the
    // user's evaluation mandate: they come from the fit and scale each
    // execution hypothesis' Θ dimensions.
    let mut g = g.clone();
    g.mark_variance = law.mark_variance;
    g.imbalance = law.imbalance;
    g.validate()?;
    g.joint.as_ref().ok_or(
        "production generation requires actual joint posterior, physical calibration and notification law",
    )?;
    Ok(program(&g, law, calibration_version)?.program)
}
fn program(g: &Generator, law: &MarketLaw, calibration_version: &str) -> Result<Built> {
    use mm_core::joint::belief_qvi::{
        JointInterventionBinding, JointOtherBinding, NotificationLeg, PhysicalEventBinding,
    };
    let joint = g
        .joint
        .as_ref()
        .ok_or("joint generation contract missing")?;
    let physical_hawkes = joint
        .physical_hawkes
        .as_ref()
        .ok_or("physical-time Hawkes not calibrated: run calibrate on exchange-time evidence")?;
    let shared_hawkes = mm_core::joint::shared::Shared::new(physical_hawkes.clone());
    if fingerprint(physical_hawkes)? != joint.delivery.physical_calibration_sha256 {
        return Err("physical calibration identity disagrees with delivery law".into());
    }
    let end = mm_core::joint::belief_qvi::model_time(g.time_origin_ns, g.expires_ns)?;
    if joint.options.end != end {
        return Err("joint solver must retain absolute authorization endpoint".into());
    }
    if let Some(risk) = &joint.path_risk {
        risk.validate()?;
        if risk.time_origin_ns != g.time_origin_ns
            || risk.money_decimals != g.contract.money_decimals
            || risk.mandate.expires_ns != Some(g.expires_ns)
        {
            return Err("path risk and model T/origin/money units disagree".into());
        }
        if let Some(law) = &risk.isolated_margin
            && (law.brackets != g.contract.maintenance
                || law.price_atoms_per_tick != g.contract.units().tick
                || law.notional_multiplier != g.contract.notional_multiplier()?)
        {
            return Err("isolated margin law differs from the venue contract".into());
        }
    }
    g.validate_joint_seed_prices()?;
    mm_core::joint::build_stage::enter("GraphClosure");
    let graph = build_graph(g)?;
    {
        use mm_core::joint::build_stage::count;
        count("modes", graph.modes.len());
        count("actions", graph.drafted[0]);
        count("progress_transitions", graph.drafted[1]);
        count("physical_transitions", graph.drafted[2]);
        count("local_transitions", graph.drafted[3]);
    }
    mm_core::joint::build_stage::enter("ProgramBuild");
    let modes = &graph.modes;
    let d = g.dimension();
    let h = g.hidden();
    let units = g.contract.units();
    let lot = units.lot;
    let tick_lot = g.contract.notional(units.tick, lot)? as f64
        / 10_f64.powi(i32::from(g.contract.money_decimals));
    let wealth = LinearWealth {
        tick_lot_value: tick_lot,
        mark_axis: g.mark_axis(),
        inventory: modes.iter().map(|m| vec![m.inventory_lots; h]).collect(),
    };
    let mut specs = Vec::new();
    let mut memory = Vec::new();
    let mut joint_wealth = Vec::new();
    let mut fill_labels = Vec::new();
    let mut physical = Vec::new();
    let mut others = Vec::new();
    let mut interventions = Vec::new();
    let mut activations = Vec::new();
    let mut templates = Vec::new();
    let mut local_execution = Vec::new();
    let mut adverse_resets = Vec::new();
    let mut order_price_fields = Vec::new();
    let mut command_price_fields = Vec::new();
    let mut exit_rules = Vec::new();
    for (mi, mode) in modes.iter().enumerate() {
        let drafts = graph.drafts(g, mi)?;
        exit_rules.push(mm_core::joint::qvi_runtime::JointExitRule {
            mode: mi,
            action_id: if joint.generated_exit.is_some() {
                exit_action(mode, &drafts.actions)?
            } else {
                String::new()
            },
        });
        let mut drift = vec![constant(0.0, d); d];
        let mut variance = vec![constant(0.0, d); d];
        let mut factors = Vec::new();
        let mut mark_loadings = vec![0.0; d];
        mark_loadings[g.mark_axis()] = 1.0;
        for (si, side) in [1, -1].into_iter().enumerate() {
            let best = g.best_price_axis(side);
            let (kappa, theta, var) = law.ou[si];
            let mut mean = constant(-f64::from(side) * kappa * theta, d);
            mean.coefficients[g.mark_axis()] = kappa;
            mean.coefficients[best] = -kappa;
            drift[best] = mean;
            mark_loadings[best] = 1.0;
            let mut loading = vec![0.0; d];
            loading[best] = -f64::from(side);
            if var > 0.0 {
                factors.push(FactorSpec {
                    loadings: loading,
                    variance: constant(var, d),
                });
            }
        }
        factors.push(FactorSpec {
            loadings: mark_loadings,
            variance: constant(law.mark_variance, d),
        });
        let axis = g.imbalance_axis();
        let (kappa, theta, sigma2) = law.imbalance;
        drift[axis] = constant(kappa * theta, d);
        drift[axis].coefficients[axis] = -kappa;
        let x = affine_axis(g, axis);
        let mut minus = x.clone();
        minus.coefficients[axis] = -sigma2;
        let mut v = constant(sigma2, d);
        v.nonlinear.push(Nonlinear::Product {
            left: Box::new(minus),
            right: Box::new(x),
        });
        variance[axis] = v;
        let mut observations = Vec::new();
        let mut received = Vec::new();
        let mut fields = vec![constant(0.0, d); mode.sides.len()];
        for side in [1, -1] {
            for (rank, (slot, _)) in live(mode, side).iter().enumerate() {
                fields[*slot] = affine_axis(g, g.price_axis(side, rank));
            }
        }
        order_price_fields.push(fields);
        command_price_fields.push(
            mode.commands
                .iter()
                .enumerate()
                .map(|(index, command)| {
                    command
                        .action
                        .has_price()
                        .then(|| affine_axis(g, g.command_axis(index)))
                })
                .collect(),
        );
        for (index, command) in mode.commands.iter().enumerate() {
            if matches!(
                command.status,
                CommandStatus::Attempted | CommandStatus::Unknown
            ) {
                activations.push(CommandActivationBinding {
                    mode: mi,
                    command: index,
                    rates_per_theta: g
                        .hypotheses
                        .iter()
                        .enumerate()
                        .map(|(theta_index, theta)| {
                            if matches!(command.action.order(), CatalogOrderRef::Absent { .. })
                                || amendment_below_physical_fills(mode, command)
                            {
                                Ok(0.0)
                            } else if matches!(command.action, CatalogCommandAction::Amend { .. }) {
                                joint
                                    .amend_cancellation
                                    .as_ref()
                                    .and_then(|c| c.activation_rates_per_theta.get(theta_index))
                                    .copied()
                                    .ok_or_else(|| {
                                        "NotIdentified: amendment activation law absent".to_string()
                                    })
                            } else {
                                Ok(1.0 / (g.activation_seconds * theta.delay_multiplier))
                            }
                        })
                        .collect::<Result<Vec<_>>>()?,
                    price_guard: if matches!(command.action, CatalogCommandAction::Amend { .. })
                        && !matches!(command.action.order(), CatalogOrderRef::Absent { .. })
                        && !amendment_below_physical_fills(mode, command)
                    {
                        vec![amend_price_guard(g, index, false)]
                    } else {
                        vec![]
                    },
                });
            }
        }
        for event in &drafts.physical {
            let rate = if event.ioc.is_some() || event.amend_cancel.is_some() {
                constant(1.0, d)
            } else {
                channel_rate(g, &shared_hawkes, event.channel)?
            };
            let label = execution_label(&event.label, &modes[event.destination].name);
            let mut reset = event.transition.reset(g, event.destination);
            if !event.fills.is_empty() {
                reset.shift[g.loss_axis()] = -(event.transition.state.inventory_lots.unsigned_abs()
                    as f64)
                    * (-g.displacement_bp).max(0.0)
                    / 1e4
                    * law.maximum_mark_ticks
                    * tick_lot;
            }
            let fills = event
                .fills
                .iter()
                .map(|(slot, lots, command)| {
                    let side = mode.sides[*slot].0;
                    let rank = live(mode, side)
                        .iter()
                        .position(|(s, _)| s == slot)
                        .ok_or("fill source rank absent")?;
                    Ok(FillLeg {
                        liquidity: Some(if event.ioc.is_some() {
                            Liquidity::Taker
                        } else {
                            Liquidity::Maker
                        }),
                        price_axis: Some(
                            command.map_or(g.price_axis(side, rank), |i| g.command_axis(i)),
                        ),
                        fee_rate: None,
                        side,
                        lots: *lots,
                        price_ticks: event.ioc.as_ref().map_or(0.0, |(_, _, outcome)| {
                            -f64::from(side) * outcome.price_improvement_ticks as f64
                        }),
                        fee: 0.0,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let paths = event
                .probabilities
                .iter()
                .enumerate()
                .filter(|(_, p)| **p > 0.0)
                .map(|(theta, probability)| LocalPath {
                    source: theta,
                    destination: theta,
                    // A Hawkes channel event runs at the regime's own
                    // intensity; an IOC or amendment outcome has no channel.
                    weight: scaled(
                        &rate,
                        if event.ioc.is_some() || event.amend_cancel.is_some() {
                            *probability
                        } else {
                            *probability * g.intensity_scale(theta)
                        },
                    ),
                    fills: fills.clone(),
                    settled_cash: 0.0,
                })
                .collect();
            joint_wealth.push(JointWealthAttachment {
                mode: mi,
                flow: FLOW.into(),
                label: label.clone(),
                wealth: wealth.clone(),
                paths,
            });
            observations.push(MarkedObservation {
                label: label.clone(),
                kernel: zeros(h, d).into(),
                wealth: zeros(h, d),
                reset,
            });
            if let Some(interval) = event.sweep {
                let quantity = interval.lower;
                received.push((
                    label.clone(),
                    event.channel,
                    Mark {
                        quantity,
                        offset: 0,
                    },
                ));
            }
            physical.push(PhysicalEventBinding {
                sweep: event.sweep,
                mode: mi,
                flow: FLOW.into(),
                label: label.clone(),
                public_label: if let Some((_, _, outcome)) = &event.ioc {
                    outcome.public_label.clone()
                } else if event.amend_cancel.is_some() {
                    None
                } else {
                    Some(event.base.clone())
                },
                completion: completion_binding(g, event)?,
                fill_legs: event
                    .fills
                    .iter()
                    .map(|(slot, quantity, command)| {
                        Ok(NotificationLeg {
                            slot: *slot,
                            command: *command,
                            quantity_atoms: quantity
                                .checked_mul(lot)
                                .ok_or("fill atom overflow")?,
                            price_offset_atoms: if let Some((_, _, outcome)) = &event.ioc {
                                outcome
                                    .price_improvement_ticks
                                    .checked_mul(units.tick)
                                    .and_then(|offset| {
                                        offset.checked_mul(-i64::from(mode.sides[*slot].0))
                                    })
                                    .ok_or("IOC price offset overflow")?
                            } else {
                                0
                            },
                        })
                    })
                    .collect::<Result<Vec<_>>>()?,
                destination_slots: event.transition.slots.clone(),
                destination_commands: event.transition.commands.clone(),
                effect_guard: event.guard.clone(),
                priority_guard: event.priority.clone(),
                price_guard: event.price_guard.clone(),
            });
            if !event.fills.is_empty() {
                fill_labels.push((label.clone(), mi));
                adverse_resets.push(AdverseSelectionReset {
                    mode: mi,
                    flow: FLOW.into(),
                    label,
                    side: mode.sides[event.fills[0].0].0,
                    displacement_bp: g.displacement_bp,
                });
            }
        }
        for event in &drafts.local {
            local_execution.push(mm_core::joint::belief_qvi::JointLocalExecutionBinding {
                mode: mi,
                command: event.command,
                status: event.status,
                reset: event.transition.reset(g, event.destination),
                destination_slots: event.transition.slots.clone(),
                destination_commands: event.transition.commands.clone(),
            });
        }
        for event in &drafts.progress {
            let label = execution_label(&event.label, &modes[event.destination].name);
            observations.push(MarkedObservation {
                label: label.clone(),
                kernel: diagonal(h, d, |theta| constant(event.rates[theta], d)).into(),
                wealth: zeros(h, d),
                reset: event.transition.reset(g, event.destination),
            });
            others.push(JointOtherBinding {
                mode: mi,
                flow: FLOW.into(),
                label,
                destination_slots: event.transition.slots.clone(),
                destination_commands: event.transition.commands.clone(),
                effect_guard: event.guard.clone(),
            });
        }
        let mut impulses = Vec::new();
        for action in &drafts.actions {
            let mut reset = action.transition.reset(g, action.destination);
            // Every command (post, amend, cancel, reduce) consumes one unit of
            // request headroom; the Core sets the unit so that any mix of
            // that many commands fits every ledger dimension (#187).
            let orders = action.commands.len();
            let request = g.request_axis();
            reset.scale[request] = 1.0;
            reset.shift[request] = -(orders as f64);
            let new_slots = action
                .transition
                .slots
                .iter()
                .enumerate()
                .filter_map(|(slot, origin)| {
                    (origin.is_none()
                        && matches!(
                            action.transition.state.sides[slot].1,
                            SideState::Order { .. }
                        ))
                    .then_some((slot, action.transition.state.sides[slot].0))
                })
                .collect();
            interventions.push(JointInterventionBinding {
                mode: mi,
                action: action.id.clone(),
                destination_slots: action.transition.slots.clone(),
                new_slots,
                destination_commands: action.transition.commands.clone(),
            });
            impulses.push(InterventionSpec {
                id: action.id.clone(),
                reset,
                wealth: constant(0.0, d),
            });
            templates.push(Template {
                mode: mi,
                action_id: action.id.clone(),
                commands: action.commands.clone(),
            });
        }
        memory.push(MemoryAttachment {
            mode: mi,
            flow: FLOW.into(),
            parameters: shared_hawkes.clone(),
            axes: vec![vec![g.buy_memory()], vec![g.sell_memory()]],
            received_marks: received,
        });
        specs.push(ModeSpec {
            resource_rank: (g.maximum_commands - mode.commands.len()) as u64,
            flows: vec![FlowSpec {
                scheduled: None,
                id: FLOW.into(),
                hidden_rates: if g.regime_rates.is_empty() {
                    zeros(h, d)
                } else {
                    g.regime_rates
                        .iter()
                        .map(|row| row.iter().map(|q| constant(*q, d)).collect())
                        .collect()
                },
                hidden_wealth: zeros(h, d),
                drift,
                variance,
                factors,
                wealth_rate: vec![constant(0.0, d); h],
                observations,
            }],
            interventions: impulses,
            terminal: vec![constant(0.0, d); h],
            resolved_boundary: None,
        });
    }
    let maximum_actions = specs
        .iter()
        .map(|m| m.interventions.len() + m.flows.len())
        .max()
        .unwrap_or(1);
    let price_domain = |side: i8| {
        let edge = &law.edge_mesh[if side > 0 { 0 } else { 1 }];
        let lo = edge.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = edge.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        if side > 0 {
            vec![law.minimum_mark_ticks - hi, law.maximum_mark_ticks - lo]
        } else {
            vec![law.minimum_mark_ticks + lo, law.maximum_mark_ticks + hi]
        }
    };
    let mut prices = vec![0.0];
    prices.extend(price_domain(1));
    prices.extend(price_domain(-1));
    let offsets = g
        .post_offsets
        .iter()
        .copied()
        .chain([g.reduce_cross_ticks])
        .map(i64::unsigned_abs)
        .max()
        .unwrap_or(0) as f64;
    let min = prices
        .iter()
        .copied()
        .filter(|v| *v > 0.0)
        .fold(f64::INFINITY, f64::min)
        - offsets;
    let max = prices.iter().copied().fold(f64::NEG_INFINITY, f64::max) + offsets;
    if !min.is_finite() || min <= 0.0 || !max.is_finite() {
        return Err("generated submitted-price support includes nonpositive prices".into());
    }
    prices = vec![0.0, min, max];
    let domain = Domain {
        axes: g
            .posterior_axes()
            .into_iter()
            .chain((0..2 * g.levels + g.maximum_commands).map(|_| prices.clone()))
            .chain([
                law.memory_mesh.clone(),
                law.memory_mesh.clone(),
                law.imbalance_mesh.clone(),
                (0..g.loss_points)
                    .map(|k| g.loss_budget * k as f64 / (g.loss_points - 1) as f64)
                    .collect(),
                vec![law.minimum_mark_ticks, law.maximum_mark_ticks],
                price_domain(1),
                price_domain(-1),
                // Request headroom (#187): set from the actual ledger at each
                // decision and consumed one unit per command. The joint value
                // representation never meshes it; this is its support only.
                vec![0.0, u32::MAX as f64],
            ])
            .collect(),
        modes: modes.len(),
        simplex_prefix: g.offset(),
        maximum_nodes: g.maximum_nodes,
    };
    let support_sha256 = fingerprint(&domain.axes)?;
    let parameter_sha256 = fingerprint(&(
        physical_hawkes,
        &joint.reduce,
        &joint.path_risk,
        &joint.terminal_target_receipts,
        &joint.amend_cancellation,
    ))?;
    let memory_basis_sha256 = fingerprint(&(
        &physical_hawkes.beta,
        physical_hawkes
            .channels
            .iter()
            .map(|c| (c.kind, c.mark_scale))
            .collect::<Vec<_>>(),
    ))?;
    let mut seed = joint.seed.clone();
    seed.known_mode = *graph
        .seed_map
        .get(seed.known_mode)
        .ok_or("known seed mode not declared")?;
    for branch in &mut seed.branches {
        branch.state.mode = *graph
            .seed_map
            .get(branch.state.mode)
            .ok_or("branch seed mode not declared")?;
    }
    let mut source_labels = std::collections::BTreeSet::new();
    for event in &physical {
        if let Some(label) = &event.public_label {
            source_labels.insert(format!("public:{label}"));
        }
    }
    for event in &others {
        source_labels.insert(format!(
            "other:{}",
            event.label.split("=>").next().ok_or("empty event label")?
        ));
    }
    let source_axes = source_labels
        .into_iter()
        .map(|label| mm_core::joint::belief_qvi::JointSourceAxes {
            label,
            axes: vec![],
        })
        .collect();
    // The release commits to each sweep interval's mass as this build
    // evaluates it (`JointLaw::sweep_masses`): the same call the rows'
    // weights were derived from.
    let sweep_masses = physical
        .iter()
        .map(|event| match event.sweep {
            None => Ok(0.0),
            Some(sweep) => physical_hawkes
                .channels
                .get(sweep.channel)
                .ok_or("sweep channel absent from the physical Hawkes")?
                .marks
                .quantity_interval_mass(0, sweep.lower, sweep.upper),
        })
        .collect::<Result<Vec<f64>>>()?;
    let mut program = Program {
        time_origin_ns: g.time_origin_ns,
        joint_seed: Some(seed.clone()),
        joint: Some(mm_core::joint::qvi_runtime::JointRuntime {
            source_axes,
            law: mm_core::joint::belief_qvi::JointLaw {
                maximum_sweep_jump_error: joint.maximum_sweep_jump_error,
                intensity_scales: if g.has_market_hypotheses() {
                    (0..g.hypotheses.len()).map(|theta| g.intensity_scale(theta)).collect()
                } else {
                    vec![]
                },
                sweep_masses,
                sweep_marks: physical_hawkes
                    .channels
                    .iter()
                    .map(|ch| ch.marks.clone())
                    .collect(),
                path_risk: joint.path_risk.clone(),
                lot_atoms: lot,
                request_headroom_axis: Some(g.request_axis()),
                catalog: modes.clone(),
                other_events: others,
                interventions,
                schema: mm_core::joint::belief_qvi::JOINT_LAW_SCHEMA,
                maximum_branches: joint.maximum_branches,
                maximum_pending: joint.maximum_pending,
                maximum_observations: joint.maximum_observations,
                delivery: joint.delivery.clone(),
                events: physical,
                command_activations: activations,
                local_execution,
                order_price_fields,
                command_price_fields,
                cache: Default::default(),
            },
            propagation: joint.propagation.clone(),
            price_atoms_per_tick: units.tick,
            mark_wealth: Some(mm_core::joint::belief_qvi::JointMarkWealth {
                mark_axis: g.mark_axis(),
                tick_lot_value: tick_lot,
            }),
            options: joint.options.clone(),
            exit: match (&joint.exit, &joint.generated_exit) {
                (Some(exit), None) => {
                    if exit.dispose_until
                        >= mm_core::joint::belief_qvi::model_time(
                            g.time_origin_ns,
                            g.next_funding_ns,
                        )?
                    {
                        return Err("disposal g would run past the next funding settlement".into());
                    }
                    let mut exit = exit.clone();
                    if let Some(tail) = &mut exit.tail {
                        tail.first_unmodeled_funding_ns = Some(g.next_funding_ns);
                    }
                    Some(exit)
                }
                (None, Some(generated)) => {
                    let dispose_until = end + generated.dispose_seconds;
                    if !generated.dispose_seconds.is_finite()
                        || generated.dispose_seconds <= 0.0
                        || dispose_until <= end
                    {
                        return Err("invalid generated disposal horizon".into());
                    }
                    // The disposal after T is inside the solved problem: it
                    // must end before the next funding settlement, or a
                    // funding cash flow would be unmodelled (§4.2).
                    if dispose_until
                        >= mm_core::joint::belief_qvi::model_time(
                            g.time_origin_ns,
                            g.next_funding_ns,
                        )?
                    {
                        return Err("disposal g would run past the next funding settlement".into());
                    }
                    Some(mm_core::joint::qvi_runtime::JointExitContract {
                        dispose_until,
                        rules: exit_rules,
                        options: mm_core::joint::qvi::SparseOptions {
                            end: dispose_until,
                            ..generated.options.clone()
                        },
                        tail: generated.tail.clone().map(|mut tail| {
                            tail.first_unmodeled_funding_ns = Some(g.next_funding_ns);
                            tail
                        }),
                    })
                }
                _ => return Err("exactly one of joint.exit and joint.generated_exit".into()),
            },
            // The one online control path: every decision is solved from
            // the live posterior (#107 item 1). The seed is replaced by the
            // migrated causal seed below.
            rooted_window: mm_core::joint::qvi_runtime::RootedWindowContract {
                seconds: g.window_seconds,
                options: joint.options.clone(),
                seed,
                minimum_review_seconds: g.minimum_review_seconds,
            },
        }),
        execution: Some(Execution {
            maximum_slots: 2 * g.levels,
            maximum_commands: g.maximum_commands,
            templates,
            catalog: Some(graph.catalog),
        }),
        identity: g.contract.identity.clone(),
        contract: Some(g.contract.clone()),
        feature_version: format!(
            "builder-v17:independent-order-prices{}+command-prices{}+hawkes-memory+depth-imbalance{}+mark+bbo",
            2 * g.levels,
            g.maximum_commands,
            g.imbalance_levels
        ),
        observation_version: "builder-v17:source-receipts+command-dag+physical-priority".into(),
        calibration_version: calibration_version.into(),
        dimension: d,
        hidden_states: h,
        hypotheses: g
            .hypotheses
            .iter()
            .enumerate()
            .map(|(index, theta)| Ok(HiddenHypothesis {
                execution_coordinate_sha256: Some(execution_coordinate(&g.contract, theta, g.receipt_seconds, g.activation_seconds)?),
                id: theta.id.clone(),
                // A regime has its own physical law: its intensity scale and
                // its row of switching rates are part of its identity.
                parameter_sha256: if !g.has_market_hypotheses() {
                    parameter_sha256.clone()
                } else {
                    fingerprint(&(
                        &parameter_sha256,
                        g.intensity_scale(index),
                        g.regime_rates.get(index),
                    ))?
                },
                memory_basis_sha256: memory_basis_sha256.clone(),
                memory_axes: vec![g.buy_memory(), g.sell_memory()],
                support_sha256: support_sha256.clone(),
            }))
            .collect::<Result<Vec<_>>>()?,
        action_evidence_summaries: vec![],
        modes: specs,
        risk_budgets: vec![],
        memory,
        joint_wealth,
        adverse_selection: Some(AdverseSelection {
            estimate_sha256: g.displacement_estimate_sha256()?,
            resets: adverse_resets,
        }),
        domain,
        numerical: Options {
            start: end - g.window_seconds,
            end,
            time_step: g.time_step_seconds,
            maximum_steps: g.maximum_steps,
            maximum_actions,
            maximum_branches: joint.maximum_branches,
            cfl: 0.5,
        },
        refinement: None,
        binding: Binding {
            features: g.features(),
            mode_signatures: modes.iter().map(|m| m.signature.clone()).collect(),
            observation: g.observation(),
        },
        baseline_action: FLOW.into(),
        expires_ns: g.expires_ns,
        maximum_review_seconds: g.maximum_review_seconds,
        edge_wealth: vec![],
        edge_accounting: Some(EdgeAccounting {
            minimum_mark_ticks: law.minimum_mark_ticks,
            maximum_mark_ticks: law.maximum_mark_ticks,
            drift_bound_ticks_per_second: g.drift_bound_ticks_per_second,
            exit_ticks: g.exit_ticks,
            failed_exit_probability: g.failed_exit_probability,
            failed_exit_ticks: g.failed_exit_ticks,
        }),
        edge_taper: vec![],
        action_support: Some(mm_core::joint::qvi_runtime::ActionSupportManifest {
            maximum_order_lots: *g.order_lots.last().ok_or("no order sizes")?,
            kinds: if joint.reduce.is_some() {
                vec![
                    "post".into(),
                    "amend".into(),
                    "cancel".into(),
                    "reduce".into(),
                ]
            } else {
                vec!["post".into(), "amend".into(), "cancel".into()]
            },
            improve_best: g.post_offsets.iter().any(|v| *v > 0),
            maximum_level_share: g.maximum_level_share,
            evidence_sha256: fingerprint(&calibration_version)?,
            exit_ticks: Some(g.exit_ticks),
        }),
    };
    program.risk_budgets = vec![RiskBudget {
        axis: g.loss_axis(),
        terminal_loss: vec![vec![constant(0.0, d); h]; program.modes.len()],
        minimum: 0.0,
        maximum: g.loss_budget,
    }];
    migrate_seed_events(g, &graph.seed_map, &mut program)?;
    // The window's seed is the same migrated causal seed the program carries.
    let seed = program.joint_seed.clone().ok_or("generated seed absent")?;
    program
        .joint
        .as_mut()
        .ok_or("generated joint runtime absent")?
        .rooted_window
        .seed = seed;
    Ok(Built {
        program,
        fill_labels,
    })
}
/// An h × h matrix of affines with `f(i)` on the diagonal, 0 elsewhere.
fn diagonal(h: usize, d: usize, f: impl Fn(usize) -> Affine) -> Vec<Vec<Affine>> {
    (0..h)
        .map(|i| {
            (0..h)
                .map(|j| if i == j { f(i) } else { constant(0.0, d) })
                .collect()
        })
        .collect()
}
fn zeros(h: usize, d: usize) -> Vec<Vec<Affine>> {
    vec![vec![constant(0.0, d); h]; h]
}

fn quantile(values: &mut [f64], q: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let k = ((values.len() - 1) as f64 * q).round() as usize;
    Some(values[k])
}
fn mesh(values: &mut [f64], points: usize) -> Result<Vec<f64>> {
    let lo = quantile(values, 0.01).ok_or("empty axis data")?;
    let hi = quantile(values, 0.99).ok_or("empty axis data")?;
    let (lo, hi) = if hi > lo {
        (lo, hi)
    } else {
        (lo - 1.0, lo + 1.0)
    };
    let n = points.max(2);
    Ok((0..n)
        .map(|k| lo + (hi - lo) * k as f64 / (n - 1) as f64)
        .collect())
}
/// Training-part series of feature `axis` (each sequence its own path).
fn series(dataset: &Dataset, axis: usize, split: f64) -> Vec<Vec<(f64, f64)>> {
    dataset
        .sequences
        .iter()
        .map(|s| {
            s.received
                .iter()
                .filter(|r| r.end <= split)
                .filter_map(|r| r.features.get(axis).copied().flatten().map(|x| (r.end, x)))
                .collect()
        })
        .collect()
}

/// A canonical initial value is usable as known context only when its source
/// packets are retained and precede the snapshot. It is not a new receipt.
fn initial_known_feature(
    sequence: &mm_core::joint::observed_training::Sequence,
    axis: usize,
) -> Option<(u64, f64)> {
    let snapshot = &sequence.initial_snapshot;
    let sources = snapshot.sources.get(axis)?;
    if sources.is_empty()
        || sources
            .iter()
            .any(|source| source.receive_ns > snapshot.sampled_ns)
    {
        return None;
    }
    Some((
        sources.iter().map(|source| source.receive_ns).max()?,
        snapshot.canonical_values.get(axis).copied().flatten()?,
    ))
}

fn book_edge_series(
    dataset: &Dataset,
    mark: usize,
    best: usize,
    side: i8,
    end: f64,
) -> Vec<Vec<(f64, f64)>> {
    dataset
        .sequences
        .iter()
        .map(|sequence| {
            // This is the actual last-received information coordinate. Mark
            // and depth packets arrive asynchronously; absence of an axis in
            // a packet is not a fresh observation of its cached value. Never
            // fill an earlier sample using a later packet or another segment.
            // Its OU fit is not a simultaneous physical-price covariance law.
            let mut last_mark = initial_known_feature(sequence, mark);
            let mut last_best = initial_known_feature(sequence, best);
            let mut path = Vec::new();
            for record in sequence.received.iter().filter(|record| record.end <= end) {
                let mark_update = record.features.get(mark).copied().flatten();
                let best_update = record.features.get(best).copied().flatten();
                if let Some(value) = mark_update {
                    last_mark = Some((record.receipt.receive_ns, value));
                }
                if let Some(value) = best_update {
                    last_best = Some((record.receipt.receive_ns, value));
                }
                if (mark_update.is_some() || best_update.is_some())
                    && let (Some((mark_ns, mark)), Some((best_ns, best))) = (last_mark, last_best)
                    && mark_ns <= record.receipt.receive_ns
                    && best_ns <= record.receipt.receive_ns
                {
                    path.push((record.end, f64::from(side) * (mark - best)));
                }
            }
            path
        })
        .collect()
}

/// The generated calibration: fits on the training part, the whole program
/// from them, the computed error terms, the batch labels of the observed
/// signatures and the report `release_calibration::qualifications` reads.
/// The one Hawkes plan of a generated release: both aggressor channels, the
/// schema's trade bins, and the deployment's measured execution latency
/// (the decay identifiability bound). `release-plan` writes it and
/// `calibrate` requires the same plan.
pub fn generated_hawkes_plan(g: &Generator, execution_latency_seconds: f64) -> Result<HawkesPlan> {
    aggressor_hawkes_plan(&g.schema.trade_lots, execution_latency_seconds)
}
/// The Hawkes plan of the public aggressor stream: both aggressor channels,
/// the given trade-size bins and the deployment latency that bounds the
/// decay. A generated release and the public market learner fit this same
/// plan, so a market law learned from public data alone is the law a joint
/// release would fit on the same evidence.
pub fn aggressor_hawkes_plan(trade_lots: &[i64], execution_latency_seconds: f64) -> Result<HawkesPlan> {
    if !execution_latency_seconds.is_finite() || execution_latency_seconds <= 0.0 {
        return Err("execution latency must be a positive measured duration (s)".into());
    }
    Ok(HawkesPlan {
        memory: 0,
        channels: vec![
            HawkesChannelPlan {
                kind: EventKind::ConsumeAsk,
                aggressor_side: 1,
            },
            HawkesChannelPlan {
                kind: EventKind::ConsumeBid,
                aggressor_side: -1,
            },
        ],
        mark_edges: trade_lots.to_vec(),
        cap_multiple: 10.0,
        options: FitOptions {
            iterations: 400,
            initial_step: 0.5,
            parameter_tolerance: 1e-6,
            objective_tolerance: 1e-9,
        },
        execution_latency_seconds,
    })
}
/// The observation contract of public market learning: the market
/// coordinates a generated release also binds (depth imbalance, official
/// mark, best bid and ask), each conditioned on its own receipt, and no
/// order, command, memory or resource coordinate. It names no capital, no
/// horizon and no exit: nothing here can qualify an action.
pub fn public_market_spec(
    time_origin_ns: u64,
    schema: &Schema,
    imbalance_levels: usize,
    support: &SupportDomain,
    maximum_market_age_ns: u64,
) -> Result<Spec> {
    let features = vec![
        Feature::DepthImbalance {
            levels: imbalance_levels,
        },
        Feature::MarkPrice,
        Feature::BestBid,
        Feature::BestAsk,
    ];
    let spec = Spec {
        time_origin_ns,
        prior_time: 0.0,
        observation: vec![FeatureObservation::Conditioned; features.len()],
        initial: State {
            mode: 0,
            coordinates: vec![0.0; features.len()],
        },
        features,
        initial_flow: FLOW.into(),
        support: support.clone(),
        maximum_market_age_ns,
        schema: schema.clone(),
        batch_labels: None,
    };
    spec.validate()?;
    Ok(spec)
}
/// The physical-time Hawkes fit of a dataset's public aggressor stream, as
/// `calibrate` runs it for a generated release: exchange event clock, depth
/// imbalance as the baseline covariate, the dataset's own train/held-out
/// split. The fit reports its held-out log-likelihood next to a Poisson
/// baseline's on the same held-out events.
pub struct PublicMarketFit {
    pub fit: fitting::HawkesFit,
    pub split_time: f64,
    pub time_resolution: f64,
    pub plan_sha256: String,
}
pub fn fit_public_market(
    runs: &[crate::training_export::PublicRun],
    time_origin_ns: u64,
    trade_lots: &[i64],
    execution_latency_seconds: f64,
    holdout_fraction: f64,
) -> Result<PublicMarketFit> {
    let plan = aggressor_hawkes_plan(trade_lots, execution_latency_seconds)?;
    let split = crate::release_calibration::split_of(
        runs.iter()
            .flat_map(|run| run.events.iter().map(|event| event.end))
            .collect(),
        holdout_fraction,
    )?
    .ok_or("window too short for a train/held-out split")?;
    // As a dataset's sequences: one without records is not one.
    let times: Vec<u64> = runs
        .iter()
        .filter(|run| !run.events.is_empty())
        .flat_map(|run| std::iter::once(run.start).chain(run.events.iter().map(|event| event.end)))
        .map(|time| mm_core::joint::belief_qvi::model_instant_ns(time_origin_ns, time))
        .collect::<Result<_>>()?;
    // The physical request replaces the windows: none are built here.
    let mut request =
        crate::release_calibration::hawkes_base(&plan, Vec::new(), &times, holdout_fraction)?;
    request.split_time = Some(split);
    let physical = physical_request(
        &request,
        time_origin_ns,
        &mut runs.iter().map(|run| run.events.as_slice().into()),
        &plan.channels,
    )?;
    let fit = fitting::fit_hawkes(&physical)?;
    Ok(PublicMarketFit {
        fit,
        split_time: split,
        time_resolution: physical.time_resolution,
        plan_sha256: fingerprint(&plan)?,
    })
}
/// The coordinate layout every generated release binds (axis order after
/// the hidden posterior prefix): independent order prices, command prices,
/// Hawkes memory, depth imbalance, the path-loss resource, Mark and BBO.
fn bound_features(levels: usize, maximum_commands: usize, imbalance_levels: usize) -> Vec<Feature> {
    let mut features = Vec::new();
    for side in [1, -1] {
        for index in 0..levels {
            features.push(Feature::SlotPrice { side, index });
        }
    }
    for index in 0..maximum_commands {
        features.push(Feature::CommandPrice { index });
    }
    features.extend([
        Feature::ObservedMemory {
            channel: 0,
            basis: 0,
        },
        Feature::ObservedMemory {
            channel: 1,
            basis: 0,
        },
        Feature::DepthImbalance {
            levels: imbalance_levels,
        },
        Feature::RiskBudget { index: 0 },
        Feature::MarkPrice,
        Feature::BestBid,
        Feature::BestAsk,
        Feature::RemainingRequests,
    ]);
    features
}
/// The mandate fields that fix a seed's coordinate layout and Θ prior.
#[derive(Debug, Clone, Deserialize)]
pub struct SeedRequest {
    #[serde(default)]
    pub receipt_seconds: Option<f64>,
    #[serde(default)]
    pub activation_seconds: Option<f64>,
    pub time_origin_ns: u64,
    pub levels: usize,
    pub maximum_commands: usize,
    pub imbalance_levels: usize,
    pub loss_budget: f64,
    pub hypotheses: Vec<ExecutionHypothesis>,
    #[serde(default)]
    pub regime_rates: Vec<Vec<f64>>,
    pub support: SupportDomain,
    pub maximum_market_age_ns: u64,
    #[serde(default)]
    pub joint: Option<SeedJoint>,
}
/// The part of the mandate's joint contract the seed needs.
#[derive(Debug, Clone, Deserialize)]
pub struct SeedJoint {
    #[serde(default)]
    pub path_risk: Option<mm_core::risk::PathRiskContract>,
}
/// The actual causal posterior seed at the end of a real Core WAL (#96):
/// every bound coordinate is the live session's own observed feature at the
/// recorded state (`observed_values`, the same values online conditioning
/// and the training export use); Hawkes memory starts from rest and the
/// path-loss resource from its budget, as online; Θ carries the mandate's
/// prior. The account's real inventory sets the seed mode. A live order or
/// an unresolved command is hidden execution state no snapshot can stand
/// for: the seed is refused and the installation lineage must be refiltered.
pub fn joint_seed_from_state(
    request: &SeedRequest,
    state: &mm_core::engine::State,
) -> Result<(
    mm_core::joint::belief_qvi::JointPosterior,
    Vec<CatalogState>,
)> {
    use mm_core::joint::belief_qvi::{
        JointBranch, JointPosterior, ThetaMeasure,
    };
    if state.orders.values().any(|o| !o.order.terminal)
        || state.commands.values().any(|c| {
            !matches!(
                c.status,
                CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned
            )
        })
    {
        return Err(
            "RequiresCausalRefilter: live orders or unresolved commands are hidden execution state; refilter the installation lineage"
                .into(),
        );
    }
    let hidden = request.hypotheses.len();
    if hidden == 0 {
        return Err("seed needs at least one execution hypothesis".into());
    }
    // Own-execution hypotheses are properties of this account's orders at
    // this venue, not of an observation run: what a retired epoch's joint
    // filter learned about them from own fills, no-fill survival and
    // receipts is the next epoch's prior (Core `execution_posterior`). Market
    // regimes are not carried: after the hole that ended the epoch the
    // market's state is unknown, and the mandate's prior stands.
    let mut priors: Vec<_> = request.hypotheses.iter().map(|h| h.prior).collect();
    if let (Some(previous), Some(receipt), Some(activation)) =
        (&state.execution_posterior, request.receipt_seconds, request.activation_seconds)
        && !previous.execution_coordinates.is_empty()
    {
        if previous.execution_coordinates.len() != previous.probabilities.len() {
            return Err("invalid retired execution coordinate layout".into());
        }
        let mut masses = BTreeMap::new();
        for (key, &mass) in previous.execution_coordinates.iter().zip(&previous.probabilities) {
            if !mass.is_finite() || mass < 0.0 {
                return Err("invalid retired execution mass".into());
            }
            *masses.entry(key.clone()).or_insert(0.0) += mass;
        }
        let keys = request.hypotheses.iter().map(|theta|
            execution_coordinate(&state.config.contract, theta, receipt, activation)
        ).collect::<Result<Vec<_>>>()?;
        if request.regime_rates.iter().enumerate().any(|(from, row)| {
            row.iter().enumerate().any(|(to, &rate)| {
                rate > 0.0 && keys.get(from) != keys.get(to)
            })
        }) {
            return Err("RequiresCausalRefilter: market transitions change the execution coordinate".into());
        }
        let mut totals = BTreeMap::new();
        for (key, &prior) in keys.iter().zip(&priors) {
            if !prior.is_finite() || prior < 0.0 { return Err("invalid regime prior".into()); }
            *totals.entry(key.clone()).or_insert(0.0) += prior;
        }
        if !masses.keys().eq(totals.keys()) || totals.values().any(|&total| total <= 0.0) {
            return Err("RequiresCausalRefilter: execution coordinate support changed".into());
        }
        // Rebuild p(execution, market) from the execution marginal and the
        // new conditional market prior. Index order and grid size may change.
        for (prior, key) in priors.iter_mut().zip(&keys) {
            *prior = (*prior / totals[key]) * masses[key];
        }
    } else if let Some(legacy) = &state.execution_posterior
        && legacy.execution_coordinates.is_empty()
        && request.regime_rates.is_empty()
        && request.hypotheses.iter().all(|h| h.intensity_multiplier == 1.0 && h.intensity_standard_errors == 0.0)
        && legacy.probabilities.len() == hidden
        && legacy.hypotheses.iter().eq(request.hypotheses.iter().map(|h| &h.id))
    {
        // Historical pure-execution releases used the ordered hypothesis IDs.
        priors.clone_from(&legacy.probabilities);
    } else if state.execution_posterior.is_some() {
        return Err("RequiresCausalRefilter: retired execution identity cannot be matched to the requested support".into());
    }
    let time = mm_core::joint::belief_qvi::model_time(request.time_origin_ns, state.clock_ns)?;
    let delivered = mm_core::contracts::delivered(
        state,
        request.time_origin_ns,
        state.clock_ns,
        &request.support,
        request.maximum_market_age_ns,
    )?;
    let features = bound_features(
        request.levels,
        request.maximum_commands,
        request.imbalance_levels,
    );
    let values = mm_core::joint::qvi_runtime::observed_values(&features, state, &delivered)?;
    let mut coordinates = priors[..hidden - 1].to_vec();
    for (feature, value) in features.iter().zip(values) {
        coordinates.push(match (value, feature) {
            (Some(x), _) => x,
            (None, Feature::ObservedMemory { .. }) => 0.0,
            // The path-loss resource is consumed only by own fills: a
            // lineage with none still holds the full budget; one with fills
            // must carry its consumed resource by refiltering (§4.3: r is
            // never reset to its initial amount).
            // The Engine's delegated resource is authoritative when a model
            // was installed on this lineage.
            (None, Feature::RiskBudget { index }) if !state.continuous_resources.is_empty() => {
                *state
                    .continuous_resources
                    .get(*index)
                    .ok_or("recorded delegated resource index absent")?
            }
            // Set to the ledger's actual headroom at every decision.
            (None, Feature::RemainingRequests) => 0.0,
            (None, Feature::RiskBudget { .. }) if state.ledger.trade_count() == 0 => {
                request.loss_budget
            }
            (None, Feature::RiskBudget { .. }) => {
                return Err("RequiresCausalRefilter: the recorded lineage has own fills; its consumed path-loss resource cannot be reset to the full budget".into());
            }
            // No order or command occupies the axis (live orders and
            // unresolved commands are refused above): the generated catalog
            // resets an empty price axis to 0, so the seed uses the same.
            (
                None,
                Feature::SlotPrice { .. }
                | Feature::SlotUnfilledLots { .. }
                | Feature::OrderPrice { .. }
                | Feature::OrderUnfilledLots { .. }
                | Feature::CommandPrice { .. }
                | Feature::IntentAge { .. },
            ) => 0.0,
            (None, other) => {
                return Err(format!(
                    "seed feature {other:?} is unobserved at the recorded state"
                ));
            }
        });
    }
    let lot = state.config.contract.units().lot;
    if lot <= 0 || state.ledger.position % lot != 0 {
        return Err("recorded position is not a whole number of lots".into());
    }
    let slots = 2 * request.levels;
    let path_risk = request
        .joint
        .as_ref()
        .and_then(|j| j.path_risk.as_ref())
        .map(|contract| {
            mm_core::joint::qvi_runtime::root_path_risk(
                contract,
                state,
                time,
                state.ledger.position,
            )
        })
        .transpose()?;
    let branch = JointBranch {
        mass: 1.0,
        theta: ThetaMeasure::new(priors)?,
        path_risk,
        state: State {
            mode: 0,
            coordinates: coordinates.clone(),
        },
        pending: vec![],
        order_keys: vec![None; slots],
        commands: vec![],
        command_effects: vec![],
        order_priority: vec![None; slots],
        next_priority: 0,
        accrued_wealth: 0.0,
        wealth_is_mean: false,
        accrued_wealth_bounds: mm_core::joint::qvi::cell_enclosure::Interval::point(0.0),
        covariance: None,
        unnotified: vec![],
    };
    let seed = JointPosterior {
        known_mode: 0,
        known_order_keys: vec![None; slots],
        known_commands: vec![],
        known_coordinates: coordinates,
        time,
        branches: vec![branch].into(),
        consumed: vec![],
        confirmed_fills: vec![],
        received_fills: vec![],
        completed_commands: vec![],
        confirmed_completions: vec![],
        terminal_claims: vec![],
    };
    let mut sides = vec![(1i8, SideState::Empty); request.levels];
    sides.extend(vec![(-1i8, SideState::Empty); request.levels]);
    Ok((
        seed,
        vec![CatalogState {
            inventory_lots: state.ledger.position / lot,
            sides,
            commands: vec![],
        }],
    ))
}
/// The Hawkes request at the exchange's event clock (physical time): every
/// aggressor trade at its transaction time T, the depth imbalance at the
/// event time E of the depth message that set it. Times from different
/// streams are merged in order; the covariate path is causal in physical
/// time (each depth message reports the book at its own E). Trades before
/// the first imbalance only warm the memory, as in the receive-time fit.
fn physical_hawkes_request(
    base: &fitting::HawkesRequest,
    dataset: &Dataset,
    channels: &[HawkesChannelPlan],
    imbalance_axis: usize,
) -> Result<fitting::HawkesRequest> {
    physical_request(
        base,
        dataset.spec.time_origin_ns,
        &mut dataset
            .sequences
            .iter()
            .zip(&dataset.annotations)
            .map(|(sequence, notes)| {
                sequence
                    .received
                    .iter()
                    .zip(notes.iter())
                    .map(|(record, note)| {
                        crate::training_export::PublicEvent::of(record, note, imbalance_axis)
                    })
                    .collect()
            }),
        channels,
    )
}
/// As `physical_hawkes_request`, of sequences already reduced to what it
/// reads of each record. One computation for a dataset and for a stream.
fn physical_request(
    base: &fitting::HawkesRequest,
    origin: u64,
    sequences: &mut dyn Iterator<Item = std::borrow::Cow<'_, [crate::training_export::PublicEvent]>>,
    channels: &[HawkesChannelPlan],
) -> Result<fitting::HawkesRequest> {
    let mut windows = Vec::new();
    let mut exchange_ns = Vec::new();
    for sequence in sequences {
        let mut events = Vec::new();
        let mut covariates = Vec::new();
        for record in sequence.iter() {
            let Some(at_ns) = record.exchange_time_ns else {
                continue;
            };
            let at = mm_core::joint::belief_qvi::model_time(origin, at_ns)?;
            exchange_ns.push(at_ns);
            for (c, plan) in channels.iter().enumerate() {
                let side = if plan.aggressor_side > 0 { 0 } else { 1 };
                if let Some(lots) = record.trades[side] {
                    events.push((at, c, lots));
                }
            }
            if let Some(x) = record.imbalance {
                covariates.push((at, vec![x]));
            }
        }
        if events.is_empty() || covariates.is_empty() {
            continue;
        }
        events.sort_by(|a, b| a.0.total_cmp(&b.0));
        covariates.sort_by(|a, b| a.0.total_cmp(&b.0));
        let start = covariates[0].0;
        let end = events
            .last()
            .map(|e| e.0)
            .unwrap_or(start)
            .max(covariates.last().map_or(start, |c| c.0));
        if end <= start {
            continue;
        }
        let (warmup, events): (Vec<_>, Vec<_>) = events.into_iter().partition(|e| e.0 < start);
        windows.push(fitting::EventWindow {
            start,
            end,
            events,
            warmup,
            covariates,
        });
    }
    if windows.is_empty() {
        return Err("no exchange-timed public trades with depth imbalance: re-export".into());
    }
    exchange_ns.sort_unstable();
    exchange_ns.dedup();
    // Exchange event times are millisecond timestamps: the same tie
    // imputation and decay identifiability bound apply at that resolution.
    let resolution = exchange_ns
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|d| *d > 0)
        .min()
        .map_or(base.time_resolution, |d| {
            (d as f64 / 1e9).max(base.time_resolution)
        });
    Ok(fitting::HawkesRequest {
        windows,
        time_resolution: resolution,
        covariates: 1,
        ..base.clone()
    })
}
/// Mean public delivery delay (s): local receive minus exchange event time
/// of every public trade record carrying an exchange time. None without one.
/// Public trade delivery delay with the clock offset (#96). For a public
/// trade, receive (local wall) − exchange time = delay − (server − local), so
/// with the dataset's `/fapi/v1/time` bounds (L, H) on server − local each
/// sample's delay lies in [raw + L, raw + H]. Every sample is kept (a
/// negative raw value is clock offset, not an outlier to drop).
fn public_trade_delivery(
    dataset: &Dataset,
) -> Result<Option<crate::release_calibration::PublicDelivery>> {
    let mut offset: Option<(i64, i64)> = None;
    for receipt in &dataset.receipt_audit {
        if let Some((lo, hi)) = receipt.clock_offset_ms {
            offset = Some(offset.map_or((lo, hi), |(a, b)| (a.min(lo), b.max(hi))));
        }
    }
    let Some(offset_ms) = offset else {
        return Ok(None);
    };
    let mut sum = 0.0;
    let mut samples = 0u64;
    let mut negative_raw = 0u64;
    for (sequence, notes) in dataset.sequences.iter().zip(&dataset.annotations) {
        for (record, note) in sequence.received.iter().zip(notes.iter()) {
            let (Some(exchange), Some(content)) = (record.receipt.exchange_time_ns, &note.content)
            else {
                continue;
            };
            if content.trades.iter().all(Option::is_none) {
                continue;
            }
            let raw = (i128::from(record.receipt.receive_ns) - i128::from(exchange)) as f64 / 1e9;
            if !raw.is_finite() {
                return Err("nonfinite public delivery sample".into());
            }
            negative_raw += u64::from(raw < 0.0);
            sum += raw;
            samples += 1;
        }
    }
    if samples == 0 {
        return Ok(None);
    }
    let raw_mean_seconds = sum / samples as f64;
    Ok(Some(crate::release_calibration::PublicDelivery {
        samples,
        negative_raw,
        raw_mean_seconds,
        offset_ms,
        mean_delay_seconds: (
            raw_mean_seconds + offset_ms.0 as f64 / 1e3,
            raw_mean_seconds + offset_ms.1 as f64 / 1e3,
        ),
    }))
}
pub(crate) fn calibrate(
    plan: &Plan,
    g: &Generator,
    dataset: &Dataset,
    dataset_sha256: String,
) -> Result<(ReleaseBuild, Report, String)> {
    mm_core::joint::build_stage::enter("HawkesFit");
    g.validate()?;
    let joint = g.joint.as_ref().ok_or(
        "production calibration requires actual joint posterior, physical calibration and notification law",
    )?;
    if dataset.spec.time_origin_ns != g.time_origin_ns {
        return Err("training dataset and generator have different fixed time origins".into());
    }
    if fingerprint(&dataset.spec.features)? != fingerprint(&g.features())? {
        return Err("dataset was not exported with this generator's features".into());
    }
    if dataset.spec.schema != g.schema {
        return Err("dataset was not exported with this generator's observation schema".into());
    }
    let plan_sha256 = crate::hash(&serde_json::to_vec(plan).map_err(|e| e.to_string())?);
    let split = split_time(dataset, g.holdout_fraction)?
        .ok_or("dataset too short for a train/held-out split")?;
    let mut caveats = vec![
        "own-order queue position and command delays are a finite hypothesis grid around declared priors (the hidden states; the online filter learns b(θ) from own fills, no-fill survival and receipts); the post-fill displacement is a declared prior; none is identified by public data, so the release is diagnostic and admits no new risk".to_string(),
        "book-edge fitting uses the causal last-received Mark/BBO information coordinate, updating only on an actual receipt of either source and never carrying across a coverage segment. Source timestamps remain in the dataset; this asynchronous series does not identify simultaneous latent prices, their covariance or a continuous physical observation law. The builder's OU/BBO and independent residual-noise assumptions remain unqualified. Live quote edges retain submitted-price anchors".to_string(),
        "source gaps are unknown evidence; survival cannot stand for missing observations, and historical reconstruction requires actual coverage or explicit unobserved propagation and reconciliation".to_string(),
        "production generation builds the reachable joint value from its actual posterior seed; dense queue/delay/action sensitivity solves are not run or treated as error bounds".to_string(),
        "path-loss resource (A1–D2 review, D1): the recursion r' = r − c(fill) is time-consistent and charges fill costs only; the total marked-wealth risk is bounded by the Core instead: after every event it latches liquidation_loss_limit (a Reduce exit) at the first crossing of the mandate's maximum loss by marked loss plus the contract's exit reserve on the open position; the exit reserve is declared, not a proven bound on the realized exit".to_string(),
        "terminal G_g uses the supplied fixed disposal policy through the same joint kernel until its disposal endpoint and accepts only fully reconciled flat absorption; a missing or unfinished policy is unsupported. Current-book exit_ticks remains a separate admission constraint, not a future disposal guarantee".to_string(),
        "independent submitted prices: each active order and each unresolved priced command has its own immutable price coordinate. Middle cancellations, price amendments, simultaneous commands and serial/overlap replacements are represented. Physical sweeps use guarded price ordering and explicit activation-time FIFO; the queue-ahead priors and finite price/size action scope remain empirically unqualified".to_string(),
        "command effectiveness: every attempted command has its own sparse NotEffective/Effective state, activation hazard and exact target/result identity. Waiting dependencies retain their original action and price. Receipt and sweep hazards are guarded by actual effects; activation and delivery priors remain unqualified without own-order evidence".to_string(),
        "joint public/private notification law: explicit physical-time calibration, pending physical inventory, notification phases and partial quantities feed one joint posterior and fixed-T value kernel; public/private deliveries condition the same physical event and never repeat its wealth. Source identities and correlation survive WAL. Declared phase parameters are not statistical evidence; finite branch-dependent covariance and received-atom likelihood share the same positive operator; continuous observation density, continuation-domain approximation and certified total errors remain NotVerified".to_string(),
        "QVI numerics (A1–D2 review, A1/A2): common-factor steps land on a mesh level of every loaded coordinate (no interpolation), which makes the factor generator locally consistent at the nodes; the multi-event term bounds the numerical chain against its exact matrix exponential only, not mesh, truncation or model error".to_string(),
        "protective reduce: explicit joint.reduce scopes can provide competing partial/full/rejected IOC outcomes, better-price taker wealth and explicit phase-dependent terminal delivery before/after fills or as a mark of the same private arrival. Absent scopes offer no Reduce value action. Parameters and provenance do not establish empirical qualification; every reachable concurrent-order inventory requires an explicit IOC scope, and unidentified private batch laws remain unsupported".to_string(),
        "funding: the finite mandate and disposal window precede next_funding_ns. Stationary disposal waits with exposure at that settlement require a funding continuation".to_string(),
    ];
    // A mandate without distance cells keeps the report, and with it the
    // calibration identity, it had before the field existed.
    if !g.depth_ahead_lots.is_empty() {
        caveats.push(format!("quote distance: an order k ticks behind its touch is reached only after {:?} lots of market volume at the better levels (the last entry for every greater distance), on top of the queue at its own level. The volumes are the mandate's (measured from the committed book at the seed state by the model lifecycle, declared otherwise) and are not updated as the book changes inside the model's horizon", g.depth_ahead_lots));
    }
    if g.has_market_hypotheses() {
        caveats.push("market regimes: the hypotheses' intensity multipliers scale the pooled fitted Hawkes law and the switching rates q_ij are declared by the mandate; neither is fitted as a regime model. The online filter weighs the regimes by the likelihood of public trades and silence and propagates them with q_ij; the QVI integrates over the same kernel. Whether the declared grid and rates describe the market is scored prequentially, not assumed".to_string());
    }
    // Hawkes of aggressor trades: the generator's one fixed plan, with the
    // deployment latency the release plan declared.
    let declared = plan
        .hawkes
        .as_ref()
        .ok_or("generated fit requires explicit deployment latency in Hawkes calibration plan")?;
    let hawkes_plan = generated_hawkes_plan(g, declared.execution_latency_seconds)?;
    if fingerprint(&hawkes_plan)? != fingerprint(declared)? {
        return Err(
            "calibration plan's Hawkes plan differs from the generator's fixed plan".into(),
        );
    }
    let mut request = hawkes_request(&hawkes_plan, dataset, g.holdout_fraction)?;
    request.split_time = Some(split);
    // Queue-reactive baseline (review of #132, item 1): the recorded depth
    // imbalance of the book at every record is the baseline covariate,
    // piecewise constant between records (the windows are the sequences
    // with records, in order, as `hawkes_windows` builds them).
    // Column of the depth imbalance among the dataset's features.
    let imbalance_axis = g.feature_index(g.imbalance_axis());
    let mut paths = Vec::new();
    for sequence in dataset.sequences.iter().filter(|s| !s.received.is_empty()) {
        let observed: Vec<(f64, Vec<f64>)> = sequence
            .received
            .iter()
            .filter_map(|r| {
                r.features
                    .get(imbalance_axis)
                    .copied()
                    .flatten()
                    .map(|x| (r.end, vec![x]))
            })
            .collect();
        let initial = initial_known_feature(sequence, imbalance_axis).map(|(_, value)| value);
        let mut path = Vec::with_capacity(observed.len() + 1);
        if let Some(x) = initial {
            path.push((sequence.start, vec![x]));
        }
        path.extend(observed);
        if path.is_empty() {
            return Err("a sequence has no observed depth imbalance: re-export".into());
        }
        paths.push(path);
    }
    if paths.len() != request.windows.len() {
        return Err("depth-imbalance paths do not match the Hawkes windows".into());
    }
    request.covariates = 1;
    for (window, path) in request.windows.iter_mut().zip(paths) {
        // Review of #132 (P0-D): no covariate value is moved back in time.
        // Where the imbalance is first observed after the sequence start,
        // the window's likelihood exposure starts there; the trades before
        // it only warm the memory (`EventWindow::warmup`).
        let first = path[0].0;
        if first > window.start {
            let (before, after): (Vec<_>, Vec<_>) =
                window.events.iter().copied().partition(|e| e.0 < first);
            window.warmup.extend(before);
            window.events = after;
            window.start = first.min(window.end);
        }
        window.covariates = path;
    }
    // A window whose covariate appears only at its end has no exposure.
    request.windows.retain(|w| w.end > w.start);
    let held_back = dataset
        .sequences
        .iter()
        .filter(|s| {
            !s.received.is_empty()
                && s.initial_features
                    .get(imbalance_axis)
                    .copied()
                    .flatten()
                    .is_none()
        })
        .count();
    if held_back > 0 {
        caveats.push(format!(
            "{held_back} sequences start without an observed depth imbalance: their Hawkes likelihood starts at its first observation (earlier trades only warm the memory)"
        ));
    }
    let hawkes = fitting::fit_hawkes(&request)?;
    let parameters = hawkes
        .parameters
        .clone()
        .ok_or_else(|| format!("Hawkes fit: {}", hawkes.status))?;
    // A1–D2 review, C1: the compensator is exact; the Collatz–Wielandt
    // certificate bounds the spectral radius of the integrated kernel
    // Σ_k A_ejk (≥ the branching matrix, g < 1), so the linear Hawkes
    // dominating the capped queue-reactive intensity is stable. That is not
    // joint stationarity or ergodicity of (depth imbalance, memory, events):
    // the baseline covariate is fitted as an exogenous Jacobi path.
    {
        let (radius, _) = mm_core::joint::numeric::stability_certificate(
            &parameters.integrated()?,
            1e-6,
            10_000,
        )?;
        caveats.push(format!(
            "Hawkes: baseline is bounded over the entire feature domain by channel caps {:?}; nonnegative normalized mark excitation is below 1 and the dominating integrated kernel has certified spectral radius ≤ {radius:e} < 1. Under finite initial memory this proves non-explosion and finite expected event counts, not a deterministic instantaneous-intensity ceiling. Joint stationarity/ergodicity with the depth-imbalance covariate is Unknown; estimator consistency is not claimed",
            parameters.channels.iter().map(|c| c.cap).collect::<Vec<_>>()
        ));
    }
    caveats.push(format!("Physical sweep rows partition the full quantity law to bound each Hawkes memory increment error by {} per second; this local bound does not certify accumulated filtering or value error", joint.maximum_sweep_jump_error));
    caveats.push(
        "the rest of a partially filled order keeps its rank's declared queue-ahead prior (its true position is part of the unidentified own-execution state)"
            .into(),
    );
    // Fit independent book edges from authoritative Mark and BBO snapshots
    // on their actual source updates, even when an own order is present.
    let mut mean_reverting = Vec::new();
    let mut ou = [(0.0, 0.0, 0.0); 2];
    let mut edge_mesh = [vec![], vec![]];
    for (si, side) in [1i8, -1].into_iter().enumerate() {
        let axis = g.feature_index(g.best_price_axis(side));
        let book_edge = |end: f64| {
            book_edge_series(
                dataset,
                g.feature_index(g.mark_axis()),
                g.feature_index(g.best_price_axis(side)),
                side,
                end,
            )
        };
        let request = DiffusionRequest {
            series: book_edge(f64::INFINITY),
            holdout_fraction: g.holdout_fraction,
            split_time: Some(split),
        };
        let fit = fitting::fit_mean_reverting_sampled(&request, g.edge_sampling_seconds)?;
        if fit.status == fitting::NO_DATA || !(fit.kappa.is_finite() && fit.kappa > 0.0) {
            return Err(format!(
                "edge {side}: no mean-reverting fit ({})",
                fit.status
            ));
        }
        ou[si] = (fit.kappa, fit.theta, fit.variance);
        let mut values: Vec<f64> = book_edge(split)
            .into_iter()
            .flatten()
            .map(|(_, x)| x)
            .collect();
        edge_mesh[si] = mesh(&mut values, g.edge_points)?;
        caveats.push(format!(
            "mean_reverting feature {axis} stores the side {side} book-edge fit of side*(official Mark - independent BBO); it is the empty-side edge law only, not an OU fit to a live own order's price edge"
        ));
        mean_reverting.push((axis, fit));
    }
    // A1–D2 review, A1: the mark factor loads both sides' edge axes (±1).
    // Its Kushner step must land on a mesh level of both at once (no
    // interpolation, which is monotone but inconsistent along a diagonal),
    // so both meshes share one spacing: the larger span over the same
    // number of cells, each mesh keeping its own lower end.
    {
        let cells = (g.edge_points.max(2) - 1) as f64;
        let span = edge_mesh
            .iter()
            .map(|m| m[m.len() - 1] - m[0])
            .fold(0.0_f64, f64::max);
        let spacing = span / cells;
        if !(spacing.is_finite() && spacing > 0.0) {
            return Err("edge meshes: degenerate common spacing".into());
        }
        for m in &mut edge_mesh {
            let lo = m[0];
            *m = (0..=cells as usize)
                .map(|k| lo + spacing * k as f64)
                .collect();
        }
    }
    // Depth imbalance: a Jacobi law dx = κ(θ − x)dt + σ·sqrt(1 − x²)dW on
    // [−1, 1]. κ and θ from the mean-reverting fit; σ² from its average
    // instantaneous variance, σ²_OU = σ²·E[1 − x²] over the training values.
    let (imbalance, imbalance_mesh) = {
        let request = DiffusionRequest {
            series: series(dataset, imbalance_axis, f64::INFINITY),
            holdout_fraction: g.holdout_fraction,
            split_time: Some(split),
        };
        let fit = fitting::fit_mean_reverting_sampled(&request, g.edge_sampling_seconds)?;
        if fit.status == fitting::NO_DATA || !(fit.kappa.is_finite() && fit.kappa > 0.0) {
            return Err(format!(
                "depth imbalance: no mean-reverting fit ({})",
                fit.status
            ));
        }
        let mut values: Vec<f64> = series(dataset, imbalance_axis, split)
            .into_iter()
            .flatten()
            .map(|(_, x)| x)
            .collect();
        let room = values.iter().map(|x| 1.0 - x * x).sum::<f64>() / values.len().max(1) as f64;
        if !(room.is_finite() && room > 0.0) {
            return Err("depth imbalance: no interior training values".into());
        }
        let theta = fit.theta.clamp(-1.0, 1.0);
        let law = (fit.kappa, theta, fit.variance / room);
        // A1–D2 review, B5. With κ > 0 and |θ| ≤ 1 the closed interval
        // [−1, 1] is invariant (diffusion 0 and drift inward at ±1), which is
        // all the solve uses (the mesh contains ±1). The endpoints are
        // unattainable from the interior only under Feller's condition
        // κ(1 ± θ) ≥ σ² (Y = (x + 1)/2 is the standard [0, 1] Jacobi
        // diffusion); otherwise the fitted law reaches them. σ²_OU/E[1 − x²]
        // → σ² holds for a stationary ergodic Jacobi path sampled at a fixed
        // interval; the resampled book imbalance (last value before each
        // sample) of a jump process is not that, so no consistency is claimed.
        let (kappa, sigma2) = (law.0, law.2);
        let feller = [kappa * (1.0 + theta), kappa * (1.0 - theta)];
        caveats.push(if feller.iter().all(|f| *f >= sigma2) {
            format!(
                "depth imbalance Jacobi law: Feller condition holds (κ(1+θ) = {:e}, κ(1−θ) = {:e} ≥ σ² = {sigma2:e}): ±1 unattainable from the interior; estimator consistency not claimed (resampled jump observations)",
                feller[0], feller[1]
            )
        } else {
            format!(
                "depth imbalance Jacobi law: Feller condition fails (κ(1+θ) = {:e}, κ(1−θ) = {:e}, σ² = {sigma2:e}): an endpoint is attainable; the closed interval stays invariant (the mesh contains ±1) but no boundary-unattainability is assumed; estimator consistency not claimed (resampled jump observations)",
                feller[0], feller[1]
            )
        });
        let mut mesh = mesh(&mut values, g.imbalance_points)?;
        let last = mesh.len() - 1;
        mesh[0] = -1.0;
        mesh[last] = 1.0;
        mesh.dedup();
        if mesh.len() < 2 {
            return Err("depth imbalance: degenerate mesh".into());
        }
        mean_reverting.push((imbalance_axis, fit));
        (law, mesh)
    };
    // Only batches containing an actual OfficialMark receipt identify a
    // mark increment. Repeated snapshots on unrelated depth/private batches
    // must not manufacture zero increments or retime the same source value.
    let mark_series: Vec<Vec<(f64, f64)>> = dataset
        .sequences
        .iter()
        .zip(&dataset.annotations)
        .map(|(s, notes)| {
            s.received
                .iter()
                .zip(notes.iter())
                .filter(|(_, note)| {
                    mm_core::observation::kinds(&note.signature)
                        .split('+')
                        .any(|kind| kind == "mark")
                })
                .filter_map(|(record, note)| note.mark_ticks.map(|mark| (record.end, mark)))
                .collect()
        })
        .collect();
    if mark_series.iter().all(|s| s.is_empty()) {
        return Err(
            "dataset has no identified OfficialMark receipt series; re-export actual mark batches"
                .into(),
        );
    }
    let mark_diffusion = fitting::fit_diffusion(&DiffusionRequest {
        series: mark_series,
        holdout_fraction: g.holdout_fraction,
        split_time: Some(split),
    })?;
    if mark_diffusion.status == fitting::NO_DATA
        || !(mark_diffusion.variance.is_finite() && mark_diffusion.variance >= 0.0)
    {
        return Err(format!(
            "official mark: no diffusion fit ({})",
            mark_diffusion.status
        ));
    }
    // Memory mesh: the memory of each channel along the training records,
    // computed by the Core's own update (`hawkes::Memory::advance` and
    // `excite`, Δh = β·q/(q + markScale) with the record's summed lots q)
    // from the same events the Hawkes fit used, so the mesh covers the
    // states the online feature reaches. The program reads one basis per
    // channel (`ObservedMemory { basis: 0 }`): a fit with more decay rates
    // would need a memory axis per rate.
    if parameters.beta.len() != 1 {
        return Err(format!(
            "Hawkes fit has {} decay rates; the generator has one memory axis per channel",
            parameters.beta.len()
        ));
    }
    let mut memory_values = vec![0.0];
    for (sequence, notes) in dataset.sequences.iter().zip(&dataset.annotations) {
        let mut memory = mm_core::joint::hawkes::Memory::empty(&parameters, sequence.start)?;
        for (record, note) in sequence.received.iter().zip(notes.iter()) {
            if record.end > split {
                break;
            }
            memory.advance(&parameters, record.end)?;
            if let Some(content) = &note.content {
                for (channel, plan) in hawkes_plan.channels.iter().enumerate() {
                    let side = if plan.aggressor_side > 0 { 0 } else { 1 };
                    if let Some(trade) = &content.trades[side] {
                        memory.excite(
                            &parameters,
                            channel,
                            &Mark {
                                quantity: trade.lots,
                                offset: 0,
                            },
                        )?;
                    }
                }
            }
            for row in &memory.h {
                memory_values.push(row[0]);
            }
        }
    }
    let mut memory_mesh = mesh(&mut memory_values, g.memory_points)?;
    memory_mesh[0] = 0.0;
    let tick = g.contract.units().tick as f64;
    let marks_ticks = (
        g.support.minimum_official_mark as f64 / tick,
        g.support.maximum_official_mark as f64 / tick,
    );
    let law = MarketLaw {
        hawkes: parameters.clone(),
        ou,
        mark_variance: mark_diffusion.variance,
        edge_mesh,
        memory_mesh,
        imbalance,
        imbalance_mesh,
        minimum_mark_ticks: marks_ticks.0,
        maximum_mark_ticks: marks_ticks.1,
    };
    // Batch labels: one aggressor side's trades by bin; side evidence
    // otherwise; the required gap and historical-trade laws.
    let mut batch_labels = BTreeMap::new();
    for signature in dataset.signatures.keys() {
        let tokens = signature.split_once('|').map_or("", |(_, t)| t);
        let kinds = mm_core::observation::kinds(signature);
        let trade: Vec<&str> = tokens
            .split(',')
            .filter(|t| t.starts_with("tb=") || t.starts_with("ts="))
            .collect();
        if kinds.split('+').any(|k| k == "trade") {
            if trade.len() != 1 {
                caveats.push(format!(
                    "unsupported batch signature (two aggressor sides): {signature}"
                ));
                continue;
            }
            let (name, rest) = trade[0].split_once('=').ok_or("bad trade token")?;
            let bin = rest.rsplit_once(":v").ok_or("bad trade bin")?.1;
            batch_labels.insert(signature.clone(), Some(format!("{name}:v{bin}")));
        } else if mm_core::contracts::conditioning_only(kinds) {
            // A conditioned update: survival and conditioning, no event.
            batch_labels.insert(signature.clone(), None);
        } else {
            // No released law (book invalid, historical trade, private,
            // cash...): left unlabelled, so online it is unknown and the
            // posterior freezes and is re-filtered.
            caveats.push(format!("no observation law (unknown online): {signature}"));
        }
    }
    // Physical-time Hawkes (§3.4/§5.1/§5.4): the same aggressor events and
    // marks at the exchange's own event clock, the depth imbalance at the
    // depth message's event time. A law supplied in the mandate is kept as
    // externally identified; null is fitted here. The delivery law's
    // physical calibration identity is bound to the law actually used.
    let (physical_parameters, physical_fit, mut physical_request) = match &joint.physical_hawkes {
        Some(supplied) => (supplied.clone(), None, None),
        None => {
            let physical =
                physical_hawkes_request(&request, dataset, &hawkes_plan.channels, imbalance_axis)?;
            let fit = fitting::fit_hawkes(&physical)?;
            let parameters = fit
                .parameters
                .clone()
                .ok_or_else(|| format!("physical-time Hawkes fit: {}", fit.status))?;
            (parameters, Some(fit), Some(physical))
        }
    };
    // Public delivery delay (local receive minus exchange event time) of
    // the public trades the physical events are matched to: the public
    // phase rate of a single-phase delivery law. Private delivery has no
    // own-order evidence here and stays the mandate's Θ prior.
    let public_delay = public_trade_delivery(dataset)?;
    let mut physical_generator = g.clone();
    {
        let j = physical_generator
            .joint
            .as_mut()
            .ok_or("joint generation contract missing")?;
        j.delivery.physical_calibration_sha256 = fingerprint(&physical_parameters)?;
        j.physical_hawkes = Some(physical_parameters);
    }
    // Estimation error of the released law's intensity scale, for the
    // hypotheses placed on its standard-error grid.
    let asks_standard_errors = g
        .hypotheses
        .iter()
        .any(|h| h.intensity_standard_errors != 0.0);
    match physical_fit.as_ref().map(|fit| fit.train_events) {
        Some(events) if events > 0 => {
            physical_generator.intensity_relative_se = 1.0 / (events as f64).sqrt();
            if asks_standard_errors {
                caveats.push(format!(
                    "statistical error of the Hawkes intensity scale: relative standard error {:e} from {events} training events (Fisher information of a multiplicative intensity scale); hypotheses sit at exp(k·z·se) of the fitted scale with z = {}. Only this direction of the fit's uncertainty is represented; the decay, excitation shape, baseline weights and mark law are taken as fitted",
                    physical_generator.intensity_relative_se, g.z
                ));
            }
        }
        _ if asks_standard_errors => {
            return Err("NotIdentified: hypotheses on the fitted intensity scale's standard-error grid need a physical Hawkes law fitted by this calibration; a supplied law has no estimation error here".into());
        }
        _ => {}
    }
    // Regime transition rates (§ fast adaptation): estimated inside the
    // declared bounds from the same exchange-clock aggressor stream, under
    // the physical law and the hypotheses' intensity scales just fixed.
    if !g.regime_rate_bounds.is_empty() {
        let physical = match physical_request.take() {
            Some(physical) => physical,
            None => physical_hawkes_request(&request, dataset, &hawkes_plan.channels, imbalance_axis)?,
        };
        let law = physical_generator
            .joint
            .as_ref()
            .and_then(|j| j.physical_hawkes.as_ref())
            .ok_or("regime rate estimate needs the physical Hawkes law")?;
        let mut streams = Vec::with_capacity(physical.windows.len());
        for window in &physical.windows {
            let steps = fitting::regime_steps(law, window, physical.time_resolution)?;
            let mut time = window.start;
            let train = steps
                .iter()
                .take_while(|step| {
                    time += step.duration;
                    time <= split
                })
                .count();
            streams.push((steps, train));
        }
        let multipliers: Vec<f64> = (0..physical_generator.hypotheses.len())
            .map(|theta| physical_generator.intensity_scale(theta))
            .collect();
        let prior: Vec<f64> = physical_generator.hypotheses.iter().map(|h| h.prior).collect();
        let fit = fitting::fit_regime_rates(
            &streams,
            &multipliers,
            &prior,
            &g.regime_rates,
            &g.regime_rate_bounds,
        )?;
        caveats.push(format!(
            "regime transition rates: {} — hidden-regime likelihood of the exchange-clock aggressor stream under the physical Hawkes law, {} training and {} held-out steps, {} likelihood evaluations; estimate minus start: {:e} nats in training, {:e} held out. The step transition exp(QΔ − diag(m)Λ) is exact only for a constant intensity over the step (first-order otherwise), the search is a coordinate golden-section search from the start rates (local), and every stream starts at the hypotheses' prior: an estimate inside the declared bounds, not an error bound. Whether the model built on it replaces the installed one is decided by its score on records neither has seen",
            if fit.adopted { "estimated rates used" } else { "start rates kept (the estimate did not improve both the training and the held-out part)" },
            fit.train_steps, fit.holdout_steps, fit.evaluations, fit.train_gain, fit.holdout_gain
        ));
        physical_generator.regime_rates = fit.rates;
    }
    {
        let j = physical_generator
            .joint
            .as_mut()
            .ok_or("joint generation contract missing")?;
        let single_phase = j.delivery.hypotheses.iter().all(|h| h.initial.len() == 1);
        match &public_delay {
            Some(d) if single_phase && d.mean_delay_seconds.0 > 0.0 => {
                let (lo, hi) = d.mean_delay_seconds;
                let mean = 0.5 * (lo + hi);
                for h in &mut j.delivery.hypotheses {
                    h.public_rates = vec![1.0 / mean];
                }
                caveats.push(format!(
                    "public delivery: single-phase rate 1/{mean:e} s; the mean delay is only enclosed in [{lo:e}, {hi:e}] s by the clock-offset bounds {:?} ms of the dataset's server-time queries ({} samples, {} with receive before exchange time, all kept); the width is clock evidence, not a fitted error; private delivery phases remain the mandate's Θ prior (no own-order evidence)",
                    d.offset_ms, d.samples, d.negative_raw
                ));
            }
            Some(d) if single_phase => caveats.push(format!(
                "public delivery: NotIdentified — mean delay enclosure [{:e}, {:e}] s (clock offset {:?} ms) is not positive; declared public rates kept",
                d.mean_delay_seconds.0, d.mean_delay_seconds.1, d.offset_ms
            )),
            Some(_) => caveats.push(
                "public delivery: multi-phase law kept as declared; only a single-phase public rate is estimated from receive − exchange time"
                    .into(),
            ),
            None => caveats.push(
                "public delivery: no public trade with an exchange time, or no server-time clock bound, in the dataset; declared public rates kept"
                    .into(),
            ),
        }
    }
    if joint.physical_hawkes.is_some() {
        caveats.push("physical-time Hawkes: supplied by the mandate and not fitted here; it has no held-out score in this calibration, so the release carries no market:hawkes qualification (the receive-clock fit in the report is another clock's law and qualifies nothing)".into());
    }
    if let Some(fit) = &physical_fit
        && let Some(p) = &fit.parameters
    {
        let (radius, _) =
            mm_core::joint::numeric::stability_certificate(&p.integrated()?, 1e-6, 10_000)?;
        caveats.push(format!(
            "physical-time Hawkes: fitted at the exchange event clock (trade T, depth E); integrated kernel spectral radius ≤ {radius:e}"
        ));
    }
    let mut report = Report {
        time_origin_ns: g.time_origin_ns,
        action_evidence_sha256: None,
        action_scores: vec![],
        dataset_sha256: dataset_sha256.clone(),
        plan_sha256,
        calibration_version: String::new(),
        split_time: Some(split),
        diffusion: vec![],
        mark_diffusion: Some(mark_diffusion.clone()),
        mean_reverting: mean_reverting.clone(),
        hawkes: Some(hawkes.clone()),
        physical_hawkes: physical_fit.clone(),
        physical_hawkes_supplied: joint.physical_hawkes.is_some(),
        public_delivery_seconds: public_delay,
        // The generated physical kernel integrates its fitted mark law, not sample means.
        hawkes_marks: vec![],
        latency: vec![],
        observed: None,
        no_data: vec![],
        caveats: caveats.clone(),
    };
    let report_sha256 = crate::hash(&serde_json::to_vec(&report).map_err(|e| e.to_string())?);
    report.calibration_version = format!(
        "builder-v17:dataset={}:plan={}:report={}",
        &dataset_sha256[..16],
        &report.plan_sha256[..16],
        &report_sha256[..16]
    );
    let built = program(&physical_generator, &law, &report.calibration_version)?;
    // Production builds use the reachable joint graph. Dense lattice
    // sensitivity solves do not supply this operator's error certificate and
    // must not run as a hidden prerequisite of joint release construction.
    let unknown = |term: &str| Estimate::Unknown {
        unknown: format!(
            "joint {term} certificate is not supplied; finite reachable construction does not certify the omitted continuous/statistical error"
        ),
    };
    // Each of these terms is computed and enforced at every decision by the
    // named conclusion of its readiness certificate; the release records
    // that, and the compile accepts no other statement for the term.
    let decided = |term: &str| -> Result<Estimate> {
        Ok(Estimate::Computed {
            computed: mm_core::joint::compile::ComputedTerm::of_joint_term(term)
                .ok_or("no decision-time computation for this error term")?,
        })
    };
    let errors = ErrorEstimation {
        maximum_nodes: joint.options.maximum_states,
        action_restriction: decided("action_restriction")?,
        belief_compression: decided("belief_compression")?,
        // Stated and checked by the compile when the mandate places
        // hypotheses on the fitted intensity scale's standard-error grid;
        // otherwise the single fitted law carries no estimation error.
        statistical: if g
            .hypotheses
            .iter()
            .any(|h| h.intensity_standard_errors != 0.0)
            && physical_generator.intensity_relative_se > 0.0
        {
            Estimate::Perturbation {
                perturbation: mm_core::joint::compile::Perturbation {
                    z: g.z,
                    fill_rate_relative_se: physical_generator.intensity_relative_se,
                    drift_mean_se_ticks: vec![],
                    evidence_sha256: report_sha256.clone(),
                    description: "relative standard error of the fitted physical Hawkes intensity scale (1/sqrt(training events)); the released hypotheses sit at exp(k·z·se) of it and every decision integrates over them. Decay, excitation shape, baseline weights and mark law are taken as fitted".into(),
                },
            }
        } else {
            unknown("statistics")
        },
        structural: decided("structural")?,
        event_tail: decided("event_tail")?,
    };
    // Missing source coverage is marginalized by the joint law; it is never
    // no-message evidence. Installation requires the actual reconstructed seed.
    let program = built.program;
    mm_core::joint::build_stage::enter("SeedProjection");
    let model = program.model()?;
    let runtime = program
        .joint
        .as_ref()
        .ok_or("generated production program lost its joint runtime")?;
    model.validate_live_joint(&runtime.law, &joint.seed)?;
    let initial = model.known_projection(&joint.seed)?;
    let risk_resources = program
        .risk_budgets
        .iter()
        .map(|budget| {
            initial
                .coordinates
                .get(budget.axis)
                .copied()
                .ok_or_else(|| "initial risk resource axis missing".to_string())
        })
        .collect::<Result<Vec<_>>>()?;
    let build = ReleaseBuild {
        program,
        initial,
        prior_evidence_hash: dataset_sha256.clone(),
        risk_resources,
        support: g.support.clone(),
        batch_labels,
        initial_flow: FLOW.into(),
        maximum_market_age_ns: g.maximum_market_age_ns,
        recovery: Some(g.recovery.clone()),
        errors,
        observation_schema: g.schema.clone(),
        qualifications: vec![],
    };
    let _ = built.fill_labels;
    Ok((build, report, report_sha256))
}
