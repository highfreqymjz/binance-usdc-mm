//! Construction of the generated joint execution and market law.
use super::{
    belief_qvi::{
        Affine, FactorSpec, FlowSpec, HiddenHypothesis, InterventionSpec, MarkedObservation,
        Nonlinear, Reset, RiskBudget,
    },
    compile::{
        AdverseSelection, AdverseSelectionReset, EdgeAccounting, JointWealthAttachment, LocalPath,
        MemoryAttachment, ModeSpec, Program,
    },
    hawkes::{EventKind, Mark, MarkContext, Parameters},
    parametric::{
        Catalog, CatalogCommand, CatalogCommandAction, CatalogMode, CatalogOrderRef, CatalogState,
        CatalogTransport, Execution, ExecutionModeKey, OrderPending, Price, SideState, Slot, Template,
        TemplateAction, TemplateCommand, execution_label,
    },
    qvi::{Domain, Options, State},
    qvi_runtime::{Binding, Feature, FeatureObservation},
    wealth::{FillLeg, LinearWealth, Liquidity},
};
use crate::{
    Result,
    contracts::{Contract, ModelRecovery, SupportDomain},
    engine::CommandStatus,
    observation::Schema,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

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
    pub seed: crate::joint::belief_qvi::JointPosterior,
    /// Exact source structures indexed by the supplied posterior modes.
    pub seed_catalog: Vec<CatalogState>,
    /// Required for any filtered history, active orders, unresolved commands or pending notifications.
    #[serde(deserialize_with = "required_nullable")]
    pub seed_law: Option<SeedLaw>,
    #[serde(deserialize_with = "required_nullable")]
    pub path_risk: Option<crate::risk::PathRiskContract>,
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
    pub delivery: crate::joint::belief_qvi::NotificationLaw,
    pub maximum_branches: usize,
    pub maximum_pending: usize,
    /// Absolute error budget for one physical Hawkes memory jump (1/s).
    pub maximum_sweep_jump_error: f64,
    pub maximum_observations: usize,
    pub propagation: crate::joint::belief_qvi::Propagation,
    pub options: crate::joint::qvi::SparseOptions,
    /// The mandate's disposal policy g generated on the generated catalog
    /// at and after T cancel every quoting
    /// order, then close inventory with the identified reduce-only IOC,
    /// waiting for receipts while commands are unresolved (final design §4.2).
    pub generated_exit: GeneratedExit,
    /// Explicit IOC outcome law from identified own-action evidence; null offers no Reduce action.
    #[serde(deserialize_with = "required_nullable")]
    pub reduce: Option<ReduceGeneration>,
    /// Compute budget, not a model term: how many execution states the
    /// release compiles, in breadth-first order from the actual seed. States
    /// reached but not compiled form the law's frontier; no modeled
    /// transition leaves them, so decisions close them with certified
    /// enclosures or refuse. The kernel of every compiled state is the same
    /// as in a complete closure.
    #[serde(default = "default_materialized_states")]
    pub materialized_states: usize,
    /// The same budget counted in compiled transitions (actions, receipt
    /// progress, physical events and local execution): the release grows
    /// with these, and the number per state depends on the fitted mark
    /// law. Expansion stops at whichever bound is reached first, after the
    /// seed's own states.
    #[serde(default = "default_materialized_transitions")]
    pub materialized_transitions: usize,
}

fn default_materialized_states() -> usize {
    256
}

fn default_materialized_transitions() -> usize {
    8000
}

/// The verified account resources a lot domain is sized from: the seed
/// state's reconciled account snapshot (`engine::AccountHealth`), in money
/// and quantity atoms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountResources {
    pub equity: i128,
    pub free_margin: i128,
    pub position_atoms: i64,
    pub observed_ns: u64,
}

impl AccountResources {
    pub fn of(health: &crate::engine::AccountHealth) -> Self {
        Self {
            equity: health.equity,
            free_margin: health.free_margin,
            position_atoms: health.reconciled_position,
            observed_ns: health.observed_ns,
        }
    }
}

/// The lot domain at the recorded reference mark, sized from the account.
/// Actual price, inventory and margin are checked again by Core at every
/// decision (the action menu's margin and exposure filters).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteSizing {
    /// The account the domain is sized from. None in public Shadow, which
    /// has no account and so no capital fact: the domain is then the
    /// venue's smallest legal order alone, a size the model values with no
    /// economic qualification (it never sends).
    #[serde(default)]
    pub account: Option<AccountResources>,
    /// Equity the mandate protects: never committed as margin.
    pub protected_product_atoms: i128,
    /// Every integer Maker lot of the resolved domain.
    #[serde(default)]
    pub resolved: Vec<i64>,
    #[serde(default)]
    pub mark_price_atoms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_lot_range: Option<[i64; 2]>,
}

/// Resolve the Maker lot domain: every integer lot from the venue's
/// minimum legal order up to the venue's maximum and the mandate's
/// authorized inventory, at the recorded mark. It is not cut at the
/// margin the account had when the release was built: every decision
/// filters the menu by the live account (`engine::AccountMargin`, free
/// margin for every reachable increase, equity for the whole reachable
/// quantity), so a larger balance admits larger orders at once and a
/// smaller one removes them, with no rebuild. With no account (public
/// Shadow) the domain is the minimum legal order alone. A domain with no
/// legal Maker order is empty: the model then has no Post action and keeps
/// observing and learning; it is not refused. The inventory bound is the
/// same domain, widened to the seed's own inventory, which must stay
/// representable for disposal.
pub fn resolve_sizing(
    g: &mut Generator,
    mark_price_atoms: i64,
    account: Option<AccountResources>,
) -> Result<()> {
    let Some(sizing) = g.sizing.as_mut() else {
        return Ok(());
    };
    if !g.order_lots.is_empty() {
        return Err("a sized mandate derives order_lots; leave them empty".into());
    }
    sizing.account = account;
    let contract = &g.contract;
    contract.validate()?;
    let tick = contract.units().tick;
    let price = mark_price_atoms - mark_price_atoms % tick;
    if price <= 0 {
        return Err("sizing needs a positive recorded mark".into());
    }
    let lot = contract.units().lot;
    let authorized = g.maximum_inventory_lots;
    let mut reference_lot_range = None;
    if let Some((minimum, venue_maximum)) = contract.limits.quantity_domain(price, false)? {
        let ceiling = venue_maximum.min(authorized);
        let maximum = match &sizing.account {
            None => minimum.min(ceiling),
            Some(_) => ceiling,
        };
        if minimum <= maximum {
            reference_lot_range = Some([minimum, maximum]);
        }
    }
    let candidates: Vec<i64> = match reference_lot_range {
        Some([minimum, maximum]) => {
            // The whole integer domain when the solver's root action budget
            // can hold every lot at every released price on both sides;
            // otherwise both ends and the bisection points between them, as
            // many as the budget holds. The rest of the domain is reported
            // unsearched with every decision (the reference range and the
            // catalog lots), never claimed valued.
            let width = maximum
                .checked_sub(minimum)
                .and_then(|span| span.checked_add(1))
                .ok_or("sizing lot-domain width overflow")?;
            let width = usize::try_from(width).map_err(|_| "sizing lot-domain width overflow")?;
            let actions = g
                .joint
                .as_ref()
                .map(|joint| joint.options.maximum_actions)
                .unwrap_or(usize::MAX);
            let per_lot = 2 * g.post_offsets.len().max(1);
            let budget = (actions / per_lot).max(2);
            if width <= budget {
                (minimum..=maximum).collect()
            } else {
                Catalog::maker_lot_seeds([minimum, maximum], budget)?
            }
        }
        None => Vec::new(),
    };

    let mut catalog_lots: std::collections::BTreeSet<_> = candidates.iter().copied().collect();
    let mut held_lots = sizing
        .account
        .map_or(0, |account| account.position_atoms.unsigned_abs() / lot.unsigned_abs());
    if let Some(joint) = &g.joint {
        // The actual seed and independently identified reduce-only laws must
        // remain representable even when their sizes are not Maker candidates.
        for state in &joint.seed_catalog {
            held_lots = held_lots.max(state.inventory_lots.unsigned_abs());
            for (_, side) in &state.sides {
                if let SideState::Order {
                    total_lots,
                    pending,
                    ..
                } = side
                {
                    catalog_lots.insert(*total_lots);
                    if let OrderPending::Amend { new_total_lots, .. } = pending {
                        catalog_lots.insert(*new_total_lots);
                    }
                }
            }
            for command in &state.commands {
                match command.action {
                    CatalogCommandAction::Post { lots, .. }
                    | CatalogCommandAction::Reduce { lots, .. } => {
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
    if catalog_lots.iter().any(|lots| *lots <= 0) {
        return Err("NoFeasibleModelOrder: seed or protection quantity is non-positive".into());
    }
    let held_lots = i64::try_from(held_lots).map_err(|_| "seed inventory overflow")?;
    g.maximum_inventory_lots = reference_lot_range.map_or(0, |[_, maximum]| maximum).max(held_lots);
    sizing.resolved = candidates;
    sizing.mark_price_atoms = Some(price);
    sizing.reference_lot_range = reference_lot_range;
    g.order_lots = catalog_lots.into_iter().collect();
    Ok(())
}

fn zero_ticks(ticks: &i64) -> bool {
    *ticks == 0
}

/// Visible IOC execution conditional on this book. Each side lists occupied
/// levels as (nonnegative ticks behind the opposing touch, whole lots).
pub fn reduce_from_book(g: &Generator, levels: [&[(i64, i64)]; 2]) -> Result<ReduceGeneration> {
    use crate::joint::belief_qvi::{CompletionArrivalPolicy, LawProvenance};
    let joint = g.joint.as_ref().ok_or("joint generation contract missing")?;
    let phases = joint.delivery.hypotheses.first()
        .ok_or("IOC law requires explicit notification phases")?.initial.len();
    for side in levels {
        if side.is_empty() || side.iter().any(|&(ticks, lots)| ticks < 0 || lots <= 0)
            || side.windows(2).any(|w| w[0].0 >= w[1].0)
        {
            return Err("IOC depth needs positive displayed lots in price order".into());
        }
    }
    let activation: Vec<f64> = g
        .hypotheses
        .iter()
        .map(|theta| 1.0 / (g.activation_seconds * theta.delay_multiplier))
        .collect();
    let receipt: Vec<Vec<f64>> = g
        .hypotheses
        .iter()
        .map(|theta| vec![1.0 / (g.receipt_seconds * theta.delay_multiplier); phases])
        .collect();
    let mut scopes = Vec::new();
    let sizes: std::collections::BTreeSet<_> = g.order_lots.iter().copied()
        .filter(|&lots| lots > 0 && lots <= g.maximum_inventory_lots)
        .collect();
    for (side, book, order_lots) in [(-1i8, levels[0]), (1i8, levels[1])]
        .into_iter()
        .flat_map(|(side, book)| sizes.iter().map(move |&lots| (side, book, lots)))
    {
        let mut filled = 0i64;
        let mut tick_lots = 0i128;
        let mut limit_distance = 0;
        for &(distance, displayed) in book {
            let take = displayed.min(order_lots - filled);
            filled += take;
            tick_lots += i128::from(take) * i128::from(distance);
            limit_distance = distance;
            if filled == order_lots {
                break;
            }
        }
        let (id, label) = if filled == order_lots {
            ("filled", "FILLED")
        } else if filled > 0 {
            ("partial", "EXPIRED")
        } else {
            ("expired", "EXPIRED")
        };
        let price_improvement_ticks = if filled > 0 {
            i64::try_from((i128::from(limit_distance) * i128::from(filled) - tick_lots) / i128::from(filled)).map_err(|_| "IOC improvement overflow")?
        } else {
            0
        };
        let probability = if filled > 0 { 1.0 } else { 0.0 };
        scopes.push(ReduceScope {
            inventory_lots: -i64::from(side) * order_lots,
            maximum_inventory_magnitude: Some(g.maximum_inventory_lots),
            opposing_touch_distance: Some(limit_distance),
            side,
            order_lots,
            outcomes: vec![ReduceOutcome {
                id: id.into(),
                filled_lots: filled,
                price_improvement_ticks,
                intensity_per_second: activation.clone(),
                receipt_label: label.into(),
                arrival_policy: CompletionArrivalPolicy::AfterFillArrivals,
                receipt_rates_per_second: receipt.clone(),
                fill_probability: vec![vec![probability; phases]; g.hypotheses.len()],
                public_label: None,
            }],
        });
    }
    let law = ReduceGeneration {
        provenance: LawProvenance::NotIdentified {
            reason: "IOC price and volume from displayed opposing depth; latency, hidden liquidity and rejection are not identified".into(),
        },
        scopes,
    };
    if law.scopes.is_empty() {
        return Err("no supported inventory to reduce".into());
    }
    law.validate(g)?;
    Ok(law)
}

/// Horizon and capacities of the generated disposal policy g.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedExit {
    /// Seconds after T by which g must be resolved (or continue on the tail).
    pub dispose_seconds: f64,
    /// Capacities; `end` is set to the disposal deadline.
    pub options: crate::joint::qvi::SparseOptions,
    #[serde(deserialize_with = "required_nullable")]
    pub tail: Option<crate::joint::qvi_runtime::JointExitTailContract>,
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
    pub model: crate::joint::belief_qvi::Model,
    pub law: crate::joint::belief_qvi::JointLaw,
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
    model: &crate::joint::belief_qvi::Model,
    law: &crate::joint::belief_qvi::JointLaw,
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
    model: &crate::joint::belief_qvi::Model,
    law: &crate::joint::belief_qvi::JointLaw,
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
        .events_of(mode)
        .map(|(i, _)| seed_event_identity(model, law, i))
        .collect::<Result<Vec<_>>>()?;
    physical.sort();
    let mut activation = law.activations_of(mode).cloned().collect::<Vec<_>>();
    for item in &mut activation {
        item.mode = 0;
    }
    activation.sort_by_key(|a| a.command);
    let mut others = law.receipts_of(mode).cloned().collect::<Vec<_>>();
    for item in &mut others {
        item.mode = 0;
    }
    others.sort_by(|a, b| (&a.flow, &a.label).cmp(&(&b.flow, &b.label)));
    let mut local = law.local_execution_of(mode).cloned().collect::<Vec<_>>();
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
    old_model: &crate::joint::belief_qvi::Model,
    old_law: &crate::joint::belief_qvi::JointLaw,
    old_mode: usize,
    new_model: &crate::joint::belief_qvi::Model,
    new_law: &crate::joint::belief_qvi::JointLaw,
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
    law.prepare_row_index();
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
    let needed = joint
        .seed
        .branches
        .iter()
        .flat_map(|branch| &branch.pending)
        .map(|pending| {
            source
                .law
                .resolve_event(&pending.event)
                .map(|(index, _)| index)
        })
        .collect::<Result<std::collections::BTreeSet<_>>>()?;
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
    let mut mapping = BTreeMap::new();
    for (event, identity) in supplied {
        let previous = &source.law.events[event];
        let mode = *seed_map
            .get(previous.mode)
            .ok_or("pending event's source mode is absent from the seed catalog")?;
        let changed = "RequiresCausalRefilter: pending event kernel/reset/wealth/delivery changed; re-filter real causal evidence under the new law";
        let mut targets = law
            .events_of(mode)
            .filter(|(_, row)| row.flow == previous.flow && row.label == previous.label);
        let (target, _) = targets.next().ok_or(changed)?;
        if targets.next().is_some() || seed_event_identity(&model, law, target)? != identity {
            return Err(changed.into());
        }
        mapping.insert(event, law.event_reference(target)?);
    }
    let seed = program.joint_seed.as_mut().ok_or("generated seed absent")?;
    for branch in &mut seed.branches {
        for pending in &mut branch.pending {
            let source_index = source.law.resolve_event(&pending.event)?.0;
            pending.event = mapping
                .get(&source_index)
                .ok_or("pending event migration absent")?
                .clone();
        }
    }
    model.validate_joint(law, seed)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalTargetReceipts {
    pub provenance: crate::joint::belief_qvi::LawProvenance,
    pub cancel_rejection_rates_per_theta: Vec<f64>,
    pub amend_rejection_rates_per_theta: Vec<f64>,
}
impl TerminalTargetReceipts {
    fn validate(&self, hypotheses: usize) -> Result<()> {
        self.provenance.validate()?;
        if [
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
    pub provenance: crate::joint::belief_qvi::LawProvenance,
    pub activation_rates_per_theta: Vec<f64>,
    pub receipt_label: String,
    pub arrival_policy: crate::joint::belief_qvi::CompletionArrivalPolicy,
    pub receipt_rates_per_second: Vec<Vec<f64>>,
}
impl AmendCancellationGeneration {
    fn validate(&self, hypotheses: usize, phases: usize) -> Result<()> {
        self.provenance.validate()?;
        if self.receipt_label.is_empty()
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
    pub provenance: crate::joint::belief_qvi::LawProvenance,
    pub scopes: Vec<ReduceScope>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReduceScope {
    /// No upper endpoint means a fitted law for precisely inventory_lots.
    /// Displayed depth for a given order size is shared across larger holdings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum_inventory_magnitude: Option<i64>,
    /// Legacy releases express the limit from the same-side touch instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opposing_touch_distance: Option<i64>,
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
    pub arrival_policy: crate::joint::belief_qvi::CompletionArrivalPolicy,
    /// Receipt intensities by execution hypothesis and delivery phase.
    pub receipt_rates_per_second: Vec<Vec<f64>>,
    /// Single-arrival terminal mark probabilities by hypothesis and phase.
    pub fill_probability: Vec<Vec<f64>>,
    #[serde(deserialize_with = "required_nullable")]
    pub public_label: Option<String>,
}
impl ReduceScope {
    fn covers_inventory(&self, inventory: i64) -> bool {
        self.inventory_lots.signum() == inventory.signum()
            && (self.inventory_lots.unsigned_abs()
                ..=self.maximum_inventory_magnitude.unwrap_or(self.inventory_lots).unsigned_abs())
                .contains(&inventory.unsigned_abs())
    }

    fn limit_price(&self, generator: &Generator) -> Price {
        let (axis_side, distance) = match self.opposing_touch_distance {
            Some(distance) => (-self.side, distance),
            None => (self.side, generator.reduce_cross_ticks),
        };
        Price {
            axis: generator.best_price_axis(axis_side),
            offset_ticks: i64::from(self.side) * distance,
        }
    }
}

impl ReduceGeneration {
    fn validate(&self, g: &Generator) -> Result<()> {
        self.provenance.validate()?;
        if self.scopes.is_empty() {
            return Err("incomplete explicit IOC outcome evidence or delivery scope".into());
        }
        let phases = g
            .joint
            .as_ref()
            .and_then(|j| j.delivery.hypotheses.first())
            .ok_or("IOC law requires explicit notification phases")?
            .initial
            .len();
        let mut ranges = std::collections::BTreeMap::new();
        for scope in &self.scopes {
            let low = scope.inventory_lots.unsigned_abs();
            let high = scope.maximum_inventory_magnitude.map_or(low, i64::unsigned_abs);
            let by_start: &mut std::collections::BTreeMap<u64, u64> =
                ranges.entry((scope.side, scope.order_lots)).or_default();
            if high < low || high > g.maximum_inventory_lots as u64
                || scope.maximum_inventory_magnitude.is_some_and(|v| v <= 0)
                || by_start.range(..=high).next_back().is_some_and(|(_, end)| *end >= low)
            {
                return Err("invalid or overlapping IOC inventory range".into());
            }
            by_start.insert(low, high);
            if (scope.opposing_touch_distance.is_none() && g.reduce_cross_ticks <= 0)
                || scope.opposing_touch_distance.is_some_and(|ticks| ticks < 0)
                || ![-1, 1].contains(&scope.side)
                || scope.order_lots <= 0
                || !g.order_lots.contains(&scope.order_lots)
                || scope.inventory_lots.unsigned_abs() > g.maximum_inventory_lots as u64
                || i128::from(scope.inventory_lots) * i128::from(scope.side) >= 0
                || i128::from(scope.order_lots) > i128::from(scope.inventory_lots).abs()
                || scope.outcomes.is_empty()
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
    /// A planned release does not enumerate its future execution modes.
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
    /// Market volume resting at an own order's own price level, by the
    /// order's distance cell behind its touch (0, 1, ..., D−1 ticks, then D
    /// or more; D = `depth_ahead_lots.len()`): an order joins the back of
    /// its level, so this volume is in front of it at that level (own
    /// orders at better ranks are added on top). The service's model
    /// lifecycle measures it from the committed book at the seed state
    /// (`depth_ahead_levels`), the two sides averaged; θ's
    /// `queue_multiplier` carries the uncertainty of the actual position.
    /// Then the command delays (s), the one-way delay (s, at most the
    /// receipt delay) after which a sent command takes effect at the
    /// venue, and the post-fill mark displacement (bp, positive in the
    /// order's favour).
    pub queue_level_lots: Vec<i64>,
    /// Provenance of the post-fill displacement (`displacement_bp`): fitted
    /// from the markouts of real own fills, or NotIdentified (then the
    /// calibration's public touch markout bound is used).
    #[serde(default = "markout_not_identified")]
    pub markout: crate::joint::belief_qvi::LawProvenance,
    /// Provenance of the ordinary exit cost (`exit_ticks`): fitted from the
    /// realized costs of real own disposal cycles, or NotIdentified.
    #[serde(default = "exit_cost_not_identified")]
    pub exit_cost: crate::joint::belief_qvi::LawProvenance,
    /// Provenance of the own-execution and exit economics: the exit costs (`exit_ticks`,
    /// `failed_exit_probability`, `failed_exit_ticks`, `reduce_cross_ticks`)
    /// and `maximum_level_share`. Public market data does not identify
    /// them; own-order evidence does. Until fitted they are a stated prior.
    #[serde(default = "own_execution_not_identified")]
    pub own_execution: crate::joint::belief_qvi::LawProvenance,
    /// Provenance of the own command delays (`receipt_seconds`,
    /// `activation_seconds`): fitted from the round trips of real own
    /// commands, or NotIdentified (then their measured REST round trip sets
    /// lower bounds at calibration).
    #[serde(default = "command_delays_not_identified")]
    pub command_delays: crate::joint::belief_qvi::LawProvenance,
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
    /// Price offset for historical fitted IOC scopes without an opposing-touch limit.
    #[serde(default, skip_serializing_if = "crate::joint::generated::zero_ticks")]
    pub reduce_cross_ticks: i64,
    /// The venue's next funding settlement (ns, Binance premiumIndex
    /// `nextFundingTime`): the authorization must end before it, so no
    /// funding cash flow falls inside the solved problem.
    pub next_funding_ns: u64,
    pub displacement_bp: f64,
    /// The estimate `displacement_bp` was released from (the calibration's
    /// public touch markout), or None for the mandate's own prior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub displacement_evidence_sha256: Option<String>,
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
    #[serde(
        default = "unit_multiplier",
        skip_serializing_if = "is_unit_multiplier"
    )]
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
fn execution_coordinate(
    contract: &Contract,
    theta: &ExecutionHypothesis,
    receipt: f64,
    activation: f64,
) -> Result<String> {
    fingerprint(&(
        "builder-v17-queue-delay-v1",
        contract,
        theta.queue_multiplier,
        receipt,
        activation,
        theta.delay_multiplier,
    ))
}

fn is_zero(value: &f64) -> bool {
    *value == 0.0
}
fn exit_cost_not_identified() -> crate::joint::belief_qvi::LawProvenance {
    crate::joint::belief_qvi::LawProvenance::NotIdentified {
        reason: "no own disposal cycle has been fitted".into(),
    }
}
fn markout_not_identified() -> crate::joint::belief_qvi::LawProvenance {
    crate::joint::belief_qvi::LawProvenance::NotIdentified {
        reason: "no own fill markout has been fitted".into(),
    }
}
fn command_delays_not_identified() -> crate::joint::belief_qvi::LawProvenance {
    crate::joint::belief_qvi::LawProvenance::NotIdentified {
        reason: "no own command round trip has been fitted".into(),
    }
}
fn own_execution_not_identified() -> crate::joint::belief_qvi::LawProvenance {
    crate::joint::belief_qvi::LawProvenance::NotIdentified {
        reason: "no own-order execution, markout or exit evidence has been fitted".into(),
    }
}
impl Generator {
    /// The laws this generator values with that real evidence has not
    /// identified, each with its stated reason.
    pub fn unidentified_laws(&self) -> Vec<String> {
        use crate::joint::belief_qvi::LawProvenance;
        let mut out = Vec::new();
        let mut note = |name: &str, provenance: &LawProvenance| {
            if let LawProvenance::NotIdentified { reason } = provenance {
                out.push(format!("{name}: {reason}"));
            }
        };
        note("own execution and exit economics", &self.own_execution);
        note("own command delays", &self.command_delays);
        note("own fill markout", &self.markout);
        note("own exit cost", &self.exit_cost);
        if let Some(joint) = &self.joint {
            note("notification delivery", &joint.delivery.provenance);
            if let Some(law) = &joint.terminal_target_receipts {
                note("terminal-target rejection", &law.provenance);
            }
            if let Some(law) = &joint.amend_cancellation {
                note("amend effect and cancellation", &law.provenance);
            }
            if let Some(law) = &joint.reduce {
                note("reduce-only IOC outcomes", &law.provenance);
            }
        }
        out
    }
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
            self.sizing
                .iter()
                .flat_map(|sizing| sizing.resolved.iter()),
        )
    }

    pub fn validate(&self) -> Result<()> {
        self.own_execution.validate()?;
        self.command_delays.validate()?;
        self.markout.validate()?;
        self.exit_cost.validate()?;
        let terminal_time =
            crate::joint::belief_qvi::model_time(self.time_origin_ns, self.expires_ns)?;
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
                            || bounds.iter().zip(rates).any(|(bound, rate)| {
                                !bound.is_finite() || *bound < 0.0 || rate > bound
                            })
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
            // A sized domain may be empty: no legal Maker order fits.
            || (self.order_lots.is_empty() && self.sizing.is_none())
            || self.order_lots.iter().any(|l| *l <= 0)
            || self.order_lots.windows(2).any(|w| w[0] >= w[1])
            || self.maximum_inventory_lots < 0
            || (self.maximum_inventory_lots == 0 && self.sizing.is_none())
            || self.post_offsets.is_empty()
            || self.queue_level_lots.len() != self.depth_ahead_lots.len() + 1
            || self.queue_level_lots.iter().any(|a| *a < 0)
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
            || self.reduce_cross_ticks < 0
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
    pub fn intensity_scale(&self, theta: usize) -> f64 {
        let h = &self.hypotheses[theta];
        h.intensity_multiplier
            * (h.intensity_standard_errors * self.z * self.intensity_relative_se).exp()
    }
    /// Whether any hypothesis differs from the others in what public data
    /// can tell apart (a market law), not only in own-execution priors.
    pub fn has_market_hypotheses(&self) -> bool {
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
    pub fn imbalance_axis(&self) -> usize {
        self.buy_memory() + 2
    }
    fn loss_axis(&self) -> usize {
        self.buy_memory() + 3
    }
    pub fn mark_axis(&self) -> usize {
        self.buy_memory() + 4
    }
    /// Conservative headroom of the actual request ledger. Each command
    /// consumes one unit; no refill is credited inside the window.
    fn request_axis(&self) -> usize {
        self.buy_memory() + 7
    }
    pub fn best_price_axis(&self, side: i8) -> usize {
        self.buy_memory() + if side > 0 { 5 } else { 6 }
    }
    /// Index of an axis among the bound features (the dataset's columns).
    pub fn feature_index(&self, axis: usize) -> usize {
        axis - self.offset()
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
    pub fn observation(&self) -> Vec<FeatureObservation> {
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
    /// Identity of the declared post-fill displacement prior the release
    /// books its own fills with (`compile::AdverseSelection`).
    pub fn displacement_estimate_sha256(&self) -> Result<String> {
        match &self.displacement_evidence_sha256 {
            Some(evidence) => fingerprint(&("public-touch-markout", self.displacement_bp, evidence)),
            None => fingerprint(&("declared-displacement-prior", self.displacement_bp)),
        }
    }
    /// Validate the observed seed and report configured capacities without
    /// compiling the future execution graph.
    pub fn size(&self) -> Result<GeneratorCapacity> {
        self.validate()?;
        self.validate_joint_seed_prices()?;
        let joint = self
            .joint
            .as_ref()
            .ok_or("joint generation contract missing")?;
        Ok(GeneratorCapacity {
            modes: None,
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
    pub fn validate_joint_seed_prices(&self) -> Result<()> {
        let seed = &self
            .joint
            .as_ref()
            .ok_or("joint generation contract missing")?
            .seed;
        crate::joint::belief_qvi::model_instant_ns(self.time_origin_ns, seed.time)?;
        let modes = seed_catalog(self)?.modes(self.contract.units().lot)?;
        let tick = self.contract.units().tick as f64;
        let check = |mode: usize,
                     coordinates: &[f64],
                     keys: &[Option<crate::joint::belief_qvi::JointOrderBinding>],
                     commands: &[crate::joint::belief_qvi::JointCommandBinding]|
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

/// The rules a generated release was compiled from: its generator (with
/// the fitted values it was built with), the fitted market law and the
/// calibration identity. Compiling a state from these is deterministic.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerationRecipe {
    pub generator: Generator,
    pub market: MarketLaw,
    pub calibration_version: String,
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
    p: &crate::joint::shared::Shared<Parameters>,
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
        cache: Default::default(),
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
use crate::joint::belief_qvi::{CommandActivationBinding, CommandEffect};

fn seed_catalog(g: &Generator) -> Result<Catalog> {
    let joint = g
        .joint
        .as_ref()
        .ok_or("joint generation contract missing")?;
    if joint.seed_catalog.is_empty() {
        return Err("explicit actual seed catalog missing".into());
    }
    let mut catalog = execution_domain(g);
    catalog.structured_modes = joint.seed_catalog.clone();
    catalog.modes(g.contract.units().lot)?;
    Ok(catalog)
}

/// Fixed constraints shared by all states of a generated kernel. No state
/// table is needed for generating a command's structural successor.
fn execution_domain(g: &Generator) -> Catalog {
    let mut sides = vec![1; g.levels];
    sides.extend(vec![-1; g.levels]);
    Catalog {
        sides,
        order_lots: g.order_lots.clone(),
        reference_maker_lot_range: g
            .sizing
            .as_ref()
            .and_then(|sizing| sizing.reference_lot_range),
        minimum_inventory_lots: -g.maximum_inventory_lots,
        maximum_inventory_lots: g.maximum_inventory_lots,
        structured_modes: Vec::new(),
        derived: Default::default(),
    }
}
fn affine_axis(g: &Generator, axis: usize) -> Affine {
    let mut a = constant(0.0, g.dimension());
    a.coefficients[axis] = 1.0;
    a
}
fn mode_state(mode: &CatalogMode) -> CatalogState {
    crate::joint::parametric::catalog_mode_state(mode)
}
fn order_slot(state: &CatalogState, order: &CatalogOrderRef) -> Option<usize> {
    crate::joint::parametric::catalog_order_slot(state, order)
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
        f: impl FnOnce(&mut crate::joint::parametric::CatalogTransport) -> Result<()>,
    ) -> Result<()> {
        use crate::joint::parametric::{CatalogPriceSource, CatalogTransport};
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
        reset.canonical()
    }
}
#[derive(Clone)]
struct ActionDraft {
    id: String,
    commands: Vec<TemplateCommand>,
    transition: Transition,
}
#[derive(Clone)]
struct ProgressDraft {
    label: String,
    transition: Transition,
    rates: Vec<f64>,
    guard: Vec<(usize, CommandEffect)>,
}
#[derive(Clone)]
struct LocalDraft {
    command: usize,
    status: CommandStatus,
    transition: Transition,
}
#[derive(Clone)]
struct PhysicalDraft {
    label: String,
    base: String,
    channel: usize,
    sweep: Option<crate::joint::belief_qvi::SweepQuantity>,
    transition: Transition,
    guard: Vec<(usize, CommandEffect)>,
    priority: Vec<usize>,
    fills: Vec<(usize, i64, Option<usize>)>,
    probabilities: Vec<f64>,
    ioc: Option<(usize, usize, ReduceOutcome)>,
    amend_cancel: Option<(usize, usize)>,
    price_guard: Vec<crate::joint::belief_qvi::JointPriceGuard>,
}
impl PhysicalDraft {
    /// A terminal report consumes a command. The physical event can enter
    /// the notification queue before that command has been consumed.
    fn acknowledged_destination(&self) -> Result<Option<CatalogState>> {
        let Some(command) = self
            .ioc
            .as_ref()
            .map(|(command, _, _)| *command)
            .or_else(|| self.amend_cancel.map(|(command, _)| command))
        else {
            return Ok(None);
        };
        let mut acknowledged = self.transition.clone();
        acknowledged.confirm(command)?;
        Ok(Some(acknowledged.state))
    }
}

/// Interned structural states. Addresses stay stable for the lifetime of
/// this store and are assigned in first-visit order.
struct ModeAddresses {
    catalog: Catalog,
    modes: Vec<CatalogMode>,
    ids: HashMap<ExecutionModeKey, usize>,
    lot: i64,
    maximum: usize,
}

struct ReachableGraph {
    addresses: ModeAddresses,
    seed_map: Vec<usize>,
    /// Drafts counted during release graph closure for build diagnostics.
    drafted: [usize; 4],
    /// Addresses below this are compiled; the rest are the frontier.
    expanded: usize,
}

/// Outgoing transitions of one execution state before assigning storage keys.
struct ModeDrafts {
    actions: Vec<ActionDraft>,
    progress: Vec<ProgressDraft>,
    physical: Vec<PhysicalDraft>,
    local: Vec<LocalDraft>,
}
impl ModeAddresses {
    fn new(catalog: Catalog, lot: i64, maximum: usize) -> Self {
        Self {
            catalog,
            modes: Vec::new(),
            ids: HashMap::new(),
            lot,
            maximum,
        }
    }

    fn id(&self, state: &CatalogState) -> Result<usize> {
        let key = self.catalog.mode_key(self.lot, state)?;
        self.ids
            .get(&key)
            .copied()
            .ok_or_else(|| "reachable graph: a transition leaves the closure".to_string())
    }

    fn intern(&mut self, state: &CatalogState) -> Result<usize> {
        let key = self.catalog.mode_key(self.lot, state)?;
        if let Some(&id) = self.ids.get(&key) {
            return Ok(id);
        }
        if self.modes.len() >= self.maximum {
            return Err(format!(
                "{}: reachable catalog capacity {} exceeded; closure incomplete",
                crate::joint::qvi::COMPUTE_DEADLINE,
                self.maximum
            ));
        }
        let id = self.modes.len();
        let mode = self.catalog.describe_mode(state, &key)?;
        self.ids.insert(key, id);
        self.catalog.structured_modes.push(state.clone());
        self.modes.push(mode);
        Ok(id)
    }

    fn truncate(&mut self, checkpoint: usize) {
        self.ids.retain(|_, id| *id < checkpoint);
        self.catalog.structured_modes.truncate(checkpoint);
        self.modes.truncate(checkpoint);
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
        g.post_offsets.iter().map(move |offset| Price {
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
                    || error
                        .contains("amended reduce-only order can exceed confirmed inventory") =>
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
                    .filter(|scope| scope.covers_inventory(mode.inventory_lots))
                {
                    let mut reduce_command = cmd(TemplateAction::Reduce {
                        side: scope.side,
                        lots: scope.order_lots,
                        price: scope.limit_price(g),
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
                    scope.covers_inventory(mode.inventory_lots) && scope.side == side
                }) {
                    add_plan(vec![cmd(TemplateAction::Reduce {
                        side,
                        lots: scope.order_lots,
                        price: scope.limit_price(g),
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
        });
    }
    Ok(out)
}
fn amend_price_guard(
    g: &Generator,
    command: usize,
    crosses: bool,
) -> crate::joint::belief_qvi::JointPriceGuard {
    crate::joint::belief_qvi::JointPriceGuard::CommandCrossesBook {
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
                rates,
                guard: vec![(index, CommandEffect::NotEffective)],
            });
            let mut success = Transition::new(g, mode);
            success.confirm(index)?;
            out.push(ProgressDraft {
                label: format!("receipt-{index}"),
                transition: success,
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
        regions = regions
            .checked_mul(rank)
            .ok_or("physical priority region count overflow")?;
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
        let swap = (pivot + 1..indices.len())
            .rev()
            .find(|&i| indices[i] > indices[pivot])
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
) -> Result<Option<crate::joint::belief_qvi::CommandCompletionBinding>> {
    let joint = g
        .joint
        .as_ref()
        .ok_or("joint generation contract missing")?;
    if let Some((command, slot)) = event.amend_cancel {
        let cancellation = joint
            .amend_cancellation
            .as_ref()
            .ok_or("amend cancellation draft lacks its identified receipt law")?;
        return Ok(Some(crate::joint::belief_qvi::CommandCompletionBinding {
            kind: crate::joint::belief_qvi::CommandCompletionKind::AmendCancelled,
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
        crate::joint::belief_qvi::CommandCompletionBinding {
            kind: crate::joint::belief_qvi::CommandCompletionKind::Reduce,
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
    channel: &crate::joint::hawkes::Channel,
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
fn physical_drafts(
    g: &Generator,
    mode: &CatalogMode,
    queue_ahead_by_theta: &[Vec<i64>],
) -> Result<Vec<PhysicalDraft>> {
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
        let regions = u32::try_from(relevant.len())
            .ok()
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
            let mut quantities = vec![(0, None); mode.sides.len()];
            let mut price_axes = vec![0; mode.sides.len()];
            for (rank, &(slot, _)) in orders.iter().enumerate() {
                let (quantity, command) = physical_quantity(mode, slot, &guard)?;
                quantities[slot] = (quantity, command);
                price_axes[slot] = command.map_or_else(|| g.price_axis(side, rank), |i| g.command_axis(i));
                if quantity > 0 {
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
                            distance_guard.push(
                                crate::joint::belief_qvi::JointPriceGuard::OrderBehindTouch {
                                    price_axis: price_axes[*slot],
                                    best_axis: g.best_price_axis(side),
                                    side,
                                    lower_ticks: *cell as i64,
                                    upper_ticks: (*cell + 1 < cells_per_order)
                                        .then_some(*cell as i64),
                                },
                            );
                        }
                    }
                    // Equal FIFO thresholds induce the same allocation for every trade size.
                    let mut allocation_hypotheses = BTreeMap::<Vec<(i64, i64)>, Vec<usize>>::new();
                    for (theta, queue_ahead) in queue_ahead_by_theta.iter().enumerate() {
                        let mut ahead = 0i64;
                        let mut reducible = (-i64::from(side) * mode.inventory_lots).max(0);
                        let mut starts = Vec::with_capacity(priority.len());
                        for (rank, slot) in priority.iter().enumerate() {
                            let (mut quantity, _) = quantities[*slot];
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
                            let volume = queue_ahead[cells[rank]]
                                .checked_add(ahead)
                                .and_then(|volume| volume.checked_add(depth_ahead(cells[rank])))
                                .ok_or("queue volume overflow")?;
                            starts.push((volume, quantity));
                            ahead = ahead
                                .checked_add(quantity)
                                .ok_or("own sweep volume overflow")?;
                        }
                        allocation_hypotheses.entry(starts).or_default().push(theta);
                    }
                    for bin in 0..=g.schema.trade_lots.len() {
                        let mut merged: BTreeMap<(Vec<i64>, i64, Option<i64>), Vec<f64>> =
                            BTreeMap::new();
                        for (starts, hypotheses) in &allocation_hypotheses {
                            let edges = &g.schema.trade_lots;
                            let bin_lo = bin.checked_sub(1).map_or(1, |i| edges[i]);
                            let bin_hi = edges.get(bin).map(|edge| edge - 1);
                            // Only enumerate queue changes inside this receipt bin. A singleton
                            // lot bin has just one sweep, however large the resting order is.
                            if bin_hi.is_some_and(|hi| hi < bin_lo) {
                                continue;
                            }
                            let mut changes = Vec::with_capacity(starts.len());
                            for &(ahead, quantity) in starts {
                                if quantity == 0 {
                                    continue;
                                }
                                let last = ahead
                                    .checked_add(quantity)
                                    .ok_or("sweep threshold overflow")?;
                                let hi = bin_hi.map_or(last, |v| v.min(last));
                                let first = ahead + 1; // quantity > 0 and last was checked
                                let Some(after_start) = bin_lo.checked_add(1) else { continue };
                                let lo = first.max(after_start);
                                if lo <= hi {
                                    changes.push((lo, hi));
                                }
                            }
                            changes.sort_unstable();
                            let mut last_change = bin_lo;
                            let mut region_count = 1usize;
                            changes.retain_mut(|(first, last)| {
                                if last_change >= *last {
                                    return false;
                                }
                                *first = (*first).max(last_change + 1);
                                last_change = *last;
                                true
                            });
                            for &(first, last) in &changes {
                                let count = usize::try_from(last - first + 1)
                                    .map_err(|_| "sweep region count overflow")?;
                                region_count = region_count.checked_add(count)
                                    .filter(|&n| n <= limit)
                                    .ok_or("physical sweep regions exceed construction capacity")?;
                            }
                            let mut breaks = std::iter::once(bin_lo)
                                .chain(changes.into_iter().flat_map(|(first, last)| first..=last))
                                .peekable();
                            while let Some(from) = breaks.next() {
                                let hi = breaks.peek().map(|next| next - 1).or(bin_hi);
                                let mut lo = from;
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
                                        .quantity_interval_mass_below_range(0, lo, end)?;
                                    if probability > 0.0 {
                                        let fills = starts
                                            .iter()
                                            .map(|(ahead, quantity)| {
                                                (from - *ahead).clamp(0, *quantity)
                                            })
                                            .collect();
                                        let probabilities = merged
                                            .entry((fills, lo, end))
                                            .or_insert_with(|| vec![0.0; g.hidden()]);
                                        for &theta in hypotheses {
                                            probabilities[theta] = probability;
                                        }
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
                                let (quantity, command) = quantities[slot];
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
                                    sweep: Some(crate::joint::belief_qvi::SweepQuantity {
                                        channel,
                                        side: -side,
                                        lower,
                                        upper,
                                    }),
                                    transition,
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
                    scope.covers_inventory(mode.inventory_lots)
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
/// Check the shared sweep law independently of execution-state reachability.
fn physical_sweep_law(joint: &JointGeneration) -> Result<&Parameters> {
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
    Ok(p)
}

fn build_graph(operator: &GeneratedOperator<'_>) -> Result<ReachableGraph> {
    let g = operator.generator;
    let seed = seed_catalog(g)?;
    let joint = g
        .joint
        .as_ref()
        .ok_or("joint generation contract missing")?;
    let mut catalog = seed;
    let seed_states = std::mem::take(&mut catalog.structured_modes);
    let mut graph = ReachableGraph {
        addresses: ModeAddresses::new(catalog, g.contract.units().lot, joint.options.maximum_states),
        seed_map: Vec::with_capacity(seed_states.len()),
        drafted: [0; 4],
        expanded: 0,
    };
    for state in &seed_states {
        let id = graph.addresses.intern(state)?;
        graph.seed_map.push(id);
    }
    if joint.materialized_states < seed_states.len() {
        return Err("materialized state budget below the seed's own execution states".into());
    }
    let mut origins = [0usize; 5];
    let mut by_commands = [0usize; 6];
    let mut index = 0;
    // Breadth-first from the actual seed: every seed state is compiled, and
    // the states nearest the seed in transitions come before farther ones.
    let seeds = graph.addresses.modes.len();
    while index < graph.addresses.modes.len()
        && (index < seeds
            || (index < joint.materialized_states
                && graph.drafted.iter().sum::<usize>() < joint.materialized_transitions))
    {
        let mode = graph.addresses.modes[index].clone();
        let drafts = operator.drafts(&mode)?;
        let mut before = graph.addresses.modes.len();
        let mut found_by = |origin: usize, now: usize| {
            origins[origin] += now - before;
            before = now;
        };
        visit_terminal_targets(g, &mode, |state| graph.addresses.intern(&state).map(|_| ()))?;
        found_by(0, graph.addresses.modes.len());
        for item in &drafts.local {
            graph.addresses.intern(&item.transition.state)?;
        }
        found_by(1, graph.addresses.modes.len());
        for item in &drafts.actions {
            graph.addresses.intern(&item.transition.state)?;
        }
        found_by(2, graph.addresses.modes.len());
        for item in &drafts.progress {
            graph.addresses.intern(&item.transition.state)?;
        }
        found_by(3, graph.addresses.modes.len());
        for draft in &drafts.physical {
            graph.addresses.intern(&draft.transition.state)?;
            if let Some(state) = draft.acknowledged_destination()? {
                graph.addresses.intern(&state)?;
            }
        }
        found_by(4, graph.addresses.modes.len());
        by_commands[mode.commands.len().min(by_commands.len() - 1)] += 1;
        let counts = [
            drafts.actions.len(),
            drafts.progress.len(),
            drafts.physical.len(),
            drafts.local.len(),
        ];
        for (total, count) in graph.drafted.iter_mut().zip(counts) {
            *total += count;
        }
        index += 1;
        {
            use crate::joint::build_stage::count;
            count("modes_found", graph.addresses.modes.len());
            count("modes_expanded", index);
            count("actions", graph.drafted[0]);
            count("progress_transitions", graph.drafted[1]);
            count("physical_transitions", graph.drafted[2]);
            count("local_transitions", graph.drafted[3]);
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
    graph.expanded = index;
    crate::joint::build_stage::count("frontier", graph.addresses.modes.len() - index);
    Ok(graph)
}

/// The program and physical fill labels consumed by release calibration.
pub struct Built {
    pub program: Program,
    pub fill_labels: Vec<(String, usize)>,
}

/// Generate a program from the fitted market law and the declared execution law.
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
/// Compiled physical kernel and exact transports for one execution state.
pub struct GeneratedMode {
    pub descriptor: CatalogMode,
    pub kernel: crate::joint::belief_qvi::Mode,
    pub bindings: GeneratedModeBindings,
}

/// Execution and delivery bindings used with the corresponding kernel row.
pub struct GeneratedModeBindings {
    pub physical: Vec<crate::joint::belief_qvi::PhysicalEventBinding>,
    pub others: Vec<crate::joint::belief_qvi::JointOtherBinding>,
    pub interventions: Vec<crate::joint::belief_qvi::JointInterventionBinding>,
    pub activations: Vec<CommandActivationBinding>,
    pub templates: Vec<Template>,
    pub local_execution: Vec<crate::joint::belief_qvi::JointLocalExecutionBinding>,
    pub order_price_fields: Vec<Affine>,
    pub command_price_fields: Vec<Option<Affine>>,
    /// Disposal action for this generated execution state.
    pub exit_rule: crate::joint::qvi_runtime::JointExitRule,
}

struct ModeRows {
    spec: ModeSpec,
    memory: MemoryAttachment,
    joint_wealth: Vec<JointWealthAttachment>,
    fill_labels: Vec<(String, usize)>,
    adverse_resets: Vec<AdverseSelectionReset>,
    bindings: GeneratedModeBindings,
}

/// Generates the same local law for a supplied execution state, independently
/// of whether any successor rows have been generated. The caller assigns
/// mode addresses and controls the lifetime of the reachable state store.
pub struct GeneratedOperator<'a> {
    generator: &'a Generator,
    market: &'a MarketLaw,
    catalog: Catalog,
    hawkes: crate::joint::shared::Shared<Parameters>,
    queue_ahead_by_theta: Vec<Vec<i64>>,
    tick_lot: f64,
    end: f64,
    /// The h × h zero matrix every mark starts its kernel and wealth from,
    /// held once (a write through it copies first).
    zero: crate::joint::shared::Shared<Vec<Vec<Affine>>>,
}

impl<'a> GeneratedOperator<'a> {
    pub fn new(g: &'a Generator, market: &'a MarketLaw) -> Result<Self> {
        g.validate()?;
        g.contract.validate()?;
        let joint = g.joint.as_ref().ok_or("joint generation contract missing")?;
        let physical_hawkes = physical_sweep_law(joint)?;
        if fingerprint(physical_hawkes)? != joint.delivery.physical_calibration_sha256 {
            return Err("physical calibration identity disagrees with delivery law".into());
        }
        let end = crate::joint::belief_qvi::model_time(g.time_origin_ns, g.expires_ns)?;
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
        let catalog = execution_domain(g);
        catalog.validate()?;
        let units = g.contract.units();
        let tick_lot = g.contract.notional(units.tick, units.lot)? as f64
            / 10_f64.powi(i32::from(g.contract.money_decimals));
        let queue_ahead_by_theta = g
            .hypotheses
            .iter()
            .map(|theta| {
                g.queue_level_lots
                    .iter()
                    .map(|&lots| (lots as f64 * theta.queue_multiplier).round() as i64)
                    .collect()
            })
            .collect();
        Ok(Self {
            generator: g,
            market,
            catalog,
            hawkes: crate::joint::shared::Shared::new(physical_hawkes.clone()),
            queue_ahead_by_theta,
            tick_lot,
            end,
            zero: crate::joint::shared::Shared::new(zeros(g.hidden(), g.dimension())),
        })
    }

    fn drafts(&self, mode: &CatalogMode) -> Result<ModeDrafts> {
        let g = self.generator;
        Ok(ModeDrafts {
            actions: action_drafts(g, &self.catalog, mode)?,
            progress: progress_drafts(g, mode)?,
            physical: physical_drafts(g, mode, &self.queue_ahead_by_theta)?,
            local: local_drafts(g, mode)?,
        })
    }

    pub fn describe(&self, state: &CatalogState) -> Result<CatalogMode> {
        self.catalog
            .derive_mode(self.generator.contract.units().lot, state)
    }

    /// Compile the joint kernel row without compiling any successor row.
    /// The resolver returns the address and canonical name of each distinct
    /// structural successor in the same store as the source. Release
    /// admission is a separate check.
    pub fn compile_row(
        &self,
        source: usize,
        state: &CatalogState,
        mut resolve: impl FnMut(&CatalogState) -> Result<(usize, String)>,
    ) -> Result<GeneratedMode> {
        use super::compile::mode::{Attachments, Compiler};

        let g = self.generator;
        let lot = g.contract.units().lot;
        let descriptor = self.describe(state)?;
        let drafts = self.drafts(&descriptor)?;
        let mut addresses = HashMap::from([(
            self.catalog.mode_key(lot, state)?,
            (source, descriptor.name.clone()),
        )]);
        let mut inventory = HashMap::from([(source, state.inventory_lots)]);
        let row = self.emit(source, &descriptor, drafts, false, |state| {
            let key = self.catalog.mode_key(lot, state)?;
            if let Some(address) = addresses.get(&key) {
                return Ok(address.clone());
            }
            let (address, name) = resolve(state)?;
            if inventory.insert(address, state.inventory_lots).is_some() {
                return Err("generated destination address aliases another execution state".into());
            }
            let destination = (address, name);
            addresses.insert(key, destination.clone());
            Ok(destination)
        })?;
        let features = g.features();
        let compiler = Compiler {
            dimension: g.dimension(),
            hidden_states: g.hidden(),
            features: &features,
        };
        let mut displacement = HashMap::with_capacity(row.adverse_resets.len());
        for reset in &row.adverse_resets {
            let factor = 1.0 + super::adverse_selection::fill_mark_displacement(
                reset.side,
                reset.displacement_bp,
            )?;
            if displacement.insert(reset.label.as_str(), factor).is_some() {
                return Err("duplicate generated adverse selection reset".into());
            }
        }
        let mut kernel = row.spec.into_mode();
        compiler.compile(
            &mut kernel,
            Some(&g.contract),
            Attachments {
                wealth: row
                    .joint_wealth
                    .iter()
                    .map(|item| (item, displacement.get(item.label.as_str()).copied()))
                    .collect(),
                displacements: row
                    .adverse_resets
                    .iter()
                    .map(|reset| (reset, g.mark_axis()))
                    .collect(),
                memory: vec![&row.memory],
            },
            |address| {
                inventory
                    .get(&address)
                    .copied()
                    .ok_or_else(|| "generated destination inventory absent".into())
            },
        )?;
        Ok(GeneratedMode {
            descriptor,
            kernel,
            bindings: row.bindings,
        })
    }

    fn emit(
        &self,
        mi: usize,
        mode: &CatalogMode,
        drafts: ModeDrafts,
        frontier: bool,
        mut resolve: impl FnMut(&CatalogState) -> Result<(usize, String)>,
    ) -> Result<ModeRows> {
        use crate::joint::belief_qvi::{
            JointInterventionBinding, JointOtherBinding, NotificationLeg, PhysicalEventBinding,
        };
        let g = self.generator;
        let law = self.market;
        let joint = g
            .joint
            .as_ref()
            .ok_or("joint generation contract missing")?;
        let tick_lot = self.tick_lot;
        let shared_hawkes = &self.hawkes;
        let units = g.contract.units();
        let lot = units.lot;
        let d = g.dimension();
        let h = g.hidden();
        let wealth = LinearWealth {
            tick_lot_value: tick_lot,
            mark_axis: g.mark_axis(),
        };
        let mut joint_wealth = Vec::new();
        let mut fill_labels = Vec::new();
        let mut physical = Vec::new();
        let mut others = Vec::new();
        let mut interventions = Vec::new();
        let mut activations = Vec::new();
        let mut templates = Vec::new();
        let mut local_execution = Vec::new();
        let mut adverse_resets = Vec::new();
        let exit_rule = crate::joint::qvi_runtime::JointExitRule {
            mode: mi,
            // A frontier state has no compiled action, hence no exit rule.
            action_id: if !frontier {
                exit_action(mode, &drafts.actions)?
            } else {
                String::new()
            },
        };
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
        let order_price_fields = fields;
        let command_price_fields = mode
            .commands
            .iter()
            .enumerate()
            .map(|(index, command)| {
                command
                    .action
                    .has_price()
                    .then(|| affine_axis(g, g.command_axis(index)))
            })
            .collect();
        for (index, command) in mode.commands.iter().enumerate() {
            if !frontier && matches!(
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
                channel_rate(g, shared_hawkes, event.channel)?
            };
            let (destination, name) = resolve(&event.transition.state)?;
            if let Some(state) = event.acknowledged_destination()? {
                resolve(&state)?;
            }
            let label = execution_label(&event.label, &name);
            let mut reset = event.transition.reset(g, destination);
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
                kernel: self.zero.clone(),
                wealth: self.zero.clone(),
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
            let (destination, _) = resolve(&event.transition.state)?;
            local_execution.push(crate::joint::belief_qvi::JointLocalExecutionBinding {
                mode: mi,
                command: event.command,
                status: event.status,
                reset: event.transition.reset(g, destination),
                destination_slots: event.transition.slots.clone(),
                destination_commands: event.transition.commands.clone(),
            });
        }
        for event in &drafts.progress {
            let (destination, name) = resolve(&event.transition.state)?;
            let label = execution_label(&event.label, &name);
            observations.push(MarkedObservation {
                label: label.clone(),
                kernel: diagonal(h, d, |theta| constant(event.rates[theta], d)).into(),
                wealth: self.zero.clone(),
                reset: event.transition.reset(g, destination),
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
            let (destination, _) = resolve(&action.transition.state)?;
            let mut reset = action.transition.reset(g, destination);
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
        let memory = MemoryAttachment {
            mode: mi,
            flow: FLOW.into(),
            parameters: shared_hawkes.clone(),
            axes: vec![vec![g.buy_memory()], vec![g.sell_memory()]],
            received_marks: received,
        };
        let spec = ModeSpec {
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
        };
        Ok(ModeRows {
            spec,
            memory,
            joint_wealth,
            fill_labels,
            adverse_resets,
            bindings: GeneratedModeBindings {
                physical,
                others,
                interventions,
                activations,
                templates,
                local_execution,
                order_price_fields,
                command_price_fields,
                exit_rule,
            },
        })
    }
}

impl GeneratedOperator<'_> {
    /// A frontier row: the continuous dynamics and Hawkes memory of the
    /// state, with no transition, action, activation or exit rule.
    pub fn compile_frontier_row(&self, address: usize, state: &CatalogState) -> Result<GeneratedMode> {
        use super::compile::mode::{Attachments, Compiler};
        let g = self.generator;
        let descriptor = self.describe(state)?;
        let empty = ModeDrafts { actions: vec![], progress: vec![], physical: vec![], local: vec![] };
        let row = self.emit(address, &descriptor, empty, true, |_| {
            Err("a frontier row has no successor".into())
        })?;
        let features = g.features();
        let compiler = Compiler {
            dimension: g.dimension(),
            hidden_states: g.hidden(),
            features: &features,
        };
        let mut kernel = row.spec.into_mode();
        compiler.compile(
            &mut kernel,
            Some(&g.contract),
            Attachments {
                wealth: vec![],
                displacements: vec![],
                memory: vec![&row.memory],
            },
            |_| Err("a frontier row has no destination".into()),
        )?;
        Ok(GeneratedMode { descriptor, kernel, bindings: row.bindings })
    }

    /// The committed quantity mass of each sweep row (`JointLaw::sweep_masses`).
    pub fn sweep_masses(&self, rows: &[crate::joint::belief_qvi::PhysicalEventBinding]) -> Result<Vec<f64>> {
        rows.iter()
            .map(|event| match event.sweep {
                None => Ok(0.0),
                Some(sweep) => self.hawkes
                    .channels
                    .get(sweep.channel)
                    .ok_or("sweep channel absent from the physical Hawkes")?
                    .marks
                    .quantity_interval_mass(0, sweep.lower, sweep.upper),
            })
            .collect()
    }
}

/// The rows a set of frontier states compiles to under a release's recipe.
pub struct FrontierExtension {
    /// The requested frontier addresses, compiled.
    pub compiled: Vec<(usize, GeneratedMode, Vec<f64>)>,
    /// States first reached by those rows, appended at the next addresses
    /// in order, as new frontier rows.
    pub appended: Vec<GeneratedMode>,
    /// The execution catalog with the appended states.
    pub catalog: Catalog,
}

/// Compile `frontier` (addresses of `catalog`'s structured states) with
/// the release's own generator and market law. Existing addresses keep
/// their meaning: the structured states are re-interned in their order,
/// and every new successor takes the next address.
pub fn extend_frontier(
    recipe: &GenerationRecipe,
    catalog: &Catalog,
    frontier: &[usize],
    capacity: usize,
) -> Result<FrontierExtension> {
    let g = &recipe.generator;
    let operator = GeneratedOperator::new(g, &recipe.market)?;
    let lot = g.contract.units().lot;
    let mut shell = catalog.clone();
    let states = std::mem::take(&mut shell.structured_modes);
    let mut addresses = ModeAddresses::new(shell, lot, capacity.max(states.len()));
    for (index, state) in states.iter().enumerate() {
        if addresses.intern(state)? != index {
            return Err("release catalog repeats an execution state".into());
        }
    }
    let base = addresses.modes.len();
    let mut compiled = Vec::with_capacity(frontier.len());
    for &address in frontier {
        let state = states.get(address).ok_or("frontier address outside the catalog")?.clone();
        let row = operator.compile_row(address, &state, |next| {
            let id = addresses.intern(next)?;
            Ok((id, addresses.modes[id].name.clone()))
        })?;
        let masses = operator.sweep_masses(&row.bindings.physical)?;
        compiled.push((address, row, masses));
    }
    let mut appended = Vec::new();
    for address in base..addresses.modes.len() {
        let state = addresses.catalog.structured_modes[address].clone();
        appended.push(operator.compile_frontier_row(address, &state)?);
    }
    Ok(FrontierExtension { compiled, appended, catalog: addresses.catalog })
}

/// Frontier stubs for `states` (addresses of `catalog`'s structured
/// states) under a release's recipe: what an evicted row returns to. The
/// state keeps its address and identity; its full row is recompiled by
/// `extend_frontier` when it is reached again.
pub fn frontier_stubs(
    recipe: &GenerationRecipe,
    catalog: &Catalog,
    states: &[usize],
) -> Result<Vec<(usize, GeneratedMode)>> {
    let operator = GeneratedOperator::new(&recipe.generator, &recipe.market)?;
    states
        .iter()
        .map(|&address| {
            let state = catalog
                .structured_modes
                .get(address)
                .ok_or("evicted address outside the catalog")?;
            Ok((address, operator.compile_frontier_row(address, state)?))
        })
        .collect()
}

/// Bounded store for a demand-driven consumer of the generated joint kernel.
/// Visiting a row interns only its direct structural successors. Their
/// kernels are compiled only when subsequently requested.
pub struct GeneratedStateStore<'operator, 'recipe> {
    operator: &'operator GeneratedOperator<'recipe>,
    addresses: ModeAddresses,
    rows: HashMap<usize, GeneratedMode>,
}

impl<'operator, 'recipe> GeneratedStateStore<'operator, 'recipe> {
    pub fn new(
        operator: &'operator GeneratedOperator<'recipe>,
        maximum_states: usize,
    ) -> Result<Self> {
        if maximum_states == 0 {
            return Err("generated state store requires positive capacity".into());
        }
        Ok(Self {
            operator,
            addresses: ModeAddresses::new(
                operator.catalog.clone(),
                operator.generator.contract.units().lot,
                maximum_states,
            ),
            rows: HashMap::new(),
        })
    }

    pub fn intern(&mut self, state: &CatalogState) -> Result<usize> {
        self.addresses.intern(state)
    }

    pub fn state(&self, address: usize) -> Option<&CatalogState> {
        self.addresses.catalog.structured_modes.get(address)
    }

    pub fn row(&mut self, address: usize) -> Result<&GeneratedMode> {
        use std::collections::hash_map::Entry;

        match self.rows.entry(address) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let addresses = &mut self.addresses;
                let state = addresses
                    .catalog
                    .structured_modes
                    .get(address)
                    .ok_or("generated source address absent")?
                    .clone();
                let checkpoint = addresses.modes.len();
                let row = match self.operator.compile_row(address, &state, |state| {
                    let target = addresses.intern(state)?;
                    Ok((target, addresses.modes[target].name.clone()))
                }) {
                    Ok(row) => row,
                    Err(error) => {
                        // A budget exit can happen after visiting several
                        // destinations. Keep the previous address space
                        // intact when the new source row cannot be compiled.
                        if addresses.modes.len() > checkpoint {
                            addresses.truncate(checkpoint);
                        }
                        return Err(error);
                    }
                };
                Ok(entry.insert(row))
            }
        }
    }
}

/// Assemble the static program for release calibration using the shared single-mode compiler.
pub fn program(g: &Generator, law: &MarketLaw, calibration_version: &str) -> Result<Built> {
    let joint = g
        .joint
        .as_ref()
        .ok_or("joint generation contract missing")?;
    let operator = GeneratedOperator::new(g, law)?;
    let physical_hawkes: &Parameters = &operator.hawkes;
    let end = operator.end;
    g.validate_joint_seed_prices()?;
    crate::joint::build_stage::enter("GraphClosure");
    let graph = build_graph(&operator)?;
    {
        use crate::joint::build_stage::count;
        count("modes", graph.addresses.modes.len());
        count("actions", graph.drafted[0]);
        count("progress_transitions", graph.drafted[1]);
        count("physical_transitions", graph.drafted[2]);
        count("local_transitions", graph.drafted[3]);
    }
    crate::joint::build_stage::enter("ProgramBuild");
    let modes = &graph.addresses.modes;
    let d = g.dimension();
    let h = g.hidden();
    let units = g.contract.units();
    let lot = units.lot;
    let tick_lot = operator.tick_lot;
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
    let expanded = graph.expanded;
    for (mi, mode) in modes.iter().enumerate() {
        // A frontier state keeps its continuous dynamics and Hawkes memory
        // and has no compiled transition, action or exit rule.
        let frontier = mi >= expanded;
        let drafts = if frontier {
            ModeDrafts { actions: vec![], progress: vec![], physical: vec![], local: vec![] }
        } else {
            operator.drafts(mode)?
        };
        let row = operator.emit(mi, mode, drafts, frontier, |state| {
            let destination = graph.addresses.id(state)?;
            Ok((destination, modes[destination].name.clone()))
        })?;
        specs.push(row.spec);
        memory.push(row.memory);
        joint_wealth.extend(row.joint_wealth);
        fill_labels.extend(row.fill_labels);
        physical.extend(row.bindings.physical);
        others.extend(row.bindings.others);
        interventions.extend(row.bindings.interventions);
        activations.extend(row.bindings.activations);
        templates.extend(row.bindings.templates);
        local_execution.extend(row.bindings.local_execution);
        adverse_resets.extend(row.adverse_resets);
        order_price_fields.push(row.bindings.order_price_fields);
        command_price_fields.push(row.bindings.command_price_fields);
        if !frontier {
            exit_rules.push(row.bindings.exit_rule);
        }
    }
    let ReachableGraph {
        addresses,
        seed_map,
        ..
    } = graph;
    let ModeAddresses { catalog, modes, ids, .. } = addresses;
    drop(ids);
    let mode_signatures = modes.iter().map(|mode| mode.signature.clone()).collect();
    let mode_count = modes.len();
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
        .chain(joint.reduce.iter().flat_map(|reduce| reduce.scopes.iter())
            .map(|scope| scope.opposing_touch_distance.unwrap_or(g.reduce_cross_ticks)))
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
    seed.known_mode = *seed_map
        .get(seed.known_mode)
        .ok_or("known seed mode not declared")?;
    for branch in &mut seed.branches {
        branch.state.mode = *seed_map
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
        .map(|label| crate::joint::belief_qvi::JointSourceAxes {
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
        joint: Some(crate::joint::qvi_runtime::JointRuntime {
            source_axes,
            law: crate::joint::belief_qvi::JointLaw {
                maximum_sweep_jump_error: joint.maximum_sweep_jump_error,
                intensity_scales: if g.has_market_hypotheses() {
                    (0..g.hypotheses.len())
                        .map(|theta| g.intensity_scale(theta))
                        .collect()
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
                catalog: modes,
                frontier: (expanded..mode_count).collect(),
                other_events: others.into(),
                interventions: interventions.into(),
                schema: crate::joint::belief_qvi::JOINT_LAW_SCHEMA,
                maximum_branches: joint.maximum_branches,
                maximum_pending: joint.maximum_pending,
                maximum_observations: joint.maximum_observations,
                delivery: joint.delivery.clone(),
                events: physical.into(),
                command_activations: activations.into(),
                local_execution: local_execution.into(),
                order_price_fields,
                command_price_fields,
                cache: Default::default(),
            },
            propagation: joint.propagation.clone(),
            price_atoms_per_tick: units.tick,
            mark_wealth: Some(crate::joint::belief_qvi::JointMarkWealth {
                mark_axis: g.mark_axis(),
                tick_lot_value: tick_lot,
            }),
            options: joint.options.clone(),
            exit: {
                let generated = &joint.generated_exit;
                let dispose_until = end + generated.dispose_seconds;
                if !generated.dispose_seconds.is_finite()
                    || generated.dispose_seconds <= 0.0
                    || dispose_until <= end
                {
                    return Err("invalid generated disposal horizon".into());
                }
                // Disposal is inside the solved problem and must finish before
                // the next funding settlement.
                if dispose_until
                    >= crate::joint::belief_qvi::model_time(
                        g.time_origin_ns,
                        g.next_funding_ns,
                    )?
                {
                    return Err("disposal g would run past the next funding settlement".into());
                }
                Some(crate::joint::qvi_runtime::JointExitContract {
                    dispose_until,
                    rules: exit_rules,
                    options: crate::joint::qvi::SparseOptions {
                        end: dispose_until,
                        ..generated.options.clone()
                    },
                    tail: generated.tail.clone().map(|mut tail| {
                        tail.first_unmodeled_funding_ns = Some(g.next_funding_ns);
                        tail
                    }),
                })
            },
            // The one online control path: every decision is solved from
            // the live posterior (#107 item 1). The seed is replaced by the
            // migrated causal seed below.
            rooted_window: crate::joint::qvi_runtime::RootedWindowContract {
                seconds: g.window_seconds,
                options: joint.options.clone(),
                seed,
                minimum_review_seconds: g.minimum_review_seconds,
            },
            recipe: Some(GenerationRecipe {
                generator: g.clone(),
                market: law.clone(),
                calibration_version: calibration_version.into(),
            }),
        }),
        execution: Some(Execution {
            maximum_slots: 2 * g.levels,
            maximum_commands: g.maximum_commands,
            templates,
            catalog: Some(catalog),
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
            .map(|(index, theta)| {
                Ok(HiddenHypothesis {
                    execution_coordinate_sha256: Some(execution_coordinate(
                        &g.contract,
                        theta,
                        g.receipt_seconds,
                        g.activation_seconds,
                    )?),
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
                })
            })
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
            mode_signatures,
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
        action_support: Some(crate::joint::qvi_runtime::ActionSupportManifest {
            maximum_order_lots: g.maker_lots().copied().max().unwrap_or(0),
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
        terminal_loss: vec![terminal_loss(g); program.modes.len()],
        minimum: 0.0,
        maximum: g.loss_budget,
    }];
    migrate_seed_events(g, &seed_map, &mut program)?;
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
/// The path-loss resource's terminal loss of a generated execution state:
/// the generated contract charges no terminal path loss in any state, so
/// every row (compiled at build or online) carries the same zero row.
pub fn terminal_loss(g: &Generator) -> Vec<Affine> {
    vec![constant(0.0, g.dimension()); g.hidden()]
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
    pub path_risk: Option<crate::risk::PathRiskContract>,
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
    state: &crate::engine::State,
) -> Result<(crate::joint::belief_qvi::JointPosterior, Vec<CatalogState>)> {
    use crate::joint::belief_qvi::{JointBranch, JointPosterior, ThetaMeasure};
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
    if let (Some(previous), Some(receipt), Some(activation)) = (
        &state.execution_posterior,
        request.receipt_seconds,
        request.activation_seconds,
    ) && !previous.execution_coordinates.is_empty()
    {
        if previous.execution_coordinates.len() != previous.probabilities.len() {
            return Err("invalid retired execution coordinate layout".into());
        }
        let mut masses = BTreeMap::new();
        for (key, &mass) in previous
            .execution_coordinates
            .iter()
            .zip(&previous.probabilities)
        {
            if !mass.is_finite() || mass < 0.0 {
                return Err("invalid retired execution mass".into());
            }
            *masses.entry(key.clone()).or_insert(0.0) += mass;
        }
        let keys = request
            .hypotheses
            .iter()
            .map(|theta| execution_coordinate(&state.config.contract, theta, receipt, activation))
            .collect::<Result<Vec<_>>>()?;
        if request.regime_rates.iter().enumerate().any(|(from, row)| {
            row.iter()
                .enumerate()
                .any(|(to, &rate)| rate > 0.0 && keys.get(from) != keys.get(to))
        }) {
            return Err(
                "RequiresCausalRefilter: market transitions change the execution coordinate".into(),
            );
        }
        let mut totals = BTreeMap::new();
        for (key, &prior) in keys.iter().zip(&priors) {
            if !prior.is_finite() || prior < 0.0 {
                return Err("invalid regime prior".into());
            }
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
    } else if state.execution_posterior.is_some() {
        return Err("RequiresCausalRefilter: retired execution identity cannot be matched to the requested support".into());
    }
    let time = crate::joint::belief_qvi::model_time(request.time_origin_ns, state.clock_ns)?;
    let delivered = crate::contracts::delivered(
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
    let values = crate::joint::qvi_runtime::observed_values(&features, state, &delivered)?;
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
            crate::joint::qvi_runtime::root_path_risk(contract, state, time, state.ledger.position)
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
        accrued_wealth_bounds: crate::joint::qvi::cell_enclosure::Interval::point(0.0),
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
