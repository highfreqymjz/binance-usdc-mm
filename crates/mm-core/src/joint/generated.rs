//! Construction of the generated joint execution and market law.
use super::{
    belief_qvi::{
        Affine, FactorSpec, FlowSpec, HiddenHypothesis, InterventionSpec, MarkedObservation,
        Nonlinear, Reset, RiskBudget,
    },
    compile::{
        EdgeAccounting, JointWealthAttachment, LocalPath,
        ModeSpec, Program,
    },
    hawkes::{EventKind, MarkContext, Parameters},
    parametric::{
        Catalog, CatalogCommand, CatalogCommandAction, CatalogMode, CatalogOrderRef, CatalogState,
        CatalogTransport, Execution, ExecutionModeKey, OrderPending, Price, SideState, Slot, Template,
        TemplateAction, TemplateCommand, execution_label,
    },
    qvi::State,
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

fn affordable_lots(
    contract: &Contract,
    price: i64,
    lot_atoms: i64,
    maximum_lots: i64,
    budget: i128,
) -> Result<i64> {
    if maximum_lots <= 0 || budget <= 0 {
        return Ok(0);
    }
    let notional_per_lot = contract.notional(price, lot_atoms)?;
    let bracket_cap = contract.maintenance.last().ok_or("missing margin ladder")?.cap;
    // The ladder's last cap is exclusive. Keep the search inside the
    // supported interval even when the venue quantity ceiling is larger.
    let bracket_lots = (bracket_cap - 1) / notional_per_lot;
    let fits = |lots: i64| -> Result<bool> {
        let notional = notional_per_lot
            .checked_mul(i128::from(lots))
            .ok_or("sized notional overflow")?;
        Ok(contract.required_margin(notional)? <= budget)
    };
    let mut low = 0;
    let mut high = maximum_lots.min(i64::try_from(bracket_lots).unwrap_or(i64::MAX));
    while low < high {
        let middle = low + (high - low) / 2 + 1;
        if fits(middle)? {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    Ok(low)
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

/// Resolve the Maker lot domain from the marked account and the exchange
/// margin ladder. A zero inventory bound asks for capital-derived sizing.
/// Core still rechecks each action against its fresher live account before
/// sending it. With no account, public Shadow represents the venue minimum.
pub fn resolve_sizing(
    g: &mut Generator,
    mark_price_atoms: i64,
    account: Option<AccountResources>,
) -> Result<()> {
    let capital_authorization = g.joint.as_ref()
        .and_then(|joint| joint.path_risk.as_ref())
        .map(|risk| (
            risk.mandate.capital_authorization,
            risk.mandate.protected_product_atoms,
        ));
    let Some(sizing) = g.sizing.as_mut() else {
        return Ok(());
    };
    if let Some((_, protected)) = capital_authorization {
        sizing.protected_product_atoms = protected;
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
    let mut reference_lot_range = None;
    if let Some((minimum, venue_maximum)) = contract.limits.quantity_domain(price, false)? {
        let ceiling = if g.maximum_inventory_lots == 0 {
            venue_maximum
        } else {
            venue_maximum.min(g.maximum_inventory_lots)
        };
        let maximum = match &sizing.account {
            None => minimum.min(ceiling),
            Some(account) => {
                if account.equity < 0 || account.free_margin < 0 {
                    return Err("sizing account has negative equity or free margin".into());
                }
                let authorized_capital = capital_authorization
                    .map_or(account.equity, |(basis, _)| basis.eligible_equity(account.equity));
                let eligible = authorized_capital
                    .saturating_sub(sizing.protected_product_atoms)
                    .max(0);
                affordable_lots(
                    contract,
                    mark_price_atoms,
                    lot,
                    ceiling,
                    eligible.min(account.free_margin),
                )?
            }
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

    let mut held_lots = sizing
        .account
        .map_or(0, |account| account.position_atoms.unsigned_abs() / lot.unsigned_abs());
    if let Some(joint) = &g.joint {
        // The actual seed and independently identified reduce-only laws must
        // remain representable even when their sizes are not Maker candidates.
        for state in &joint.seed_catalog {
            held_lots = held_lots.max(state.inventory_lots.unsigned_abs());
        }
    }
    let held_lots = i64::try_from(held_lots).map_err(|_| "seed inventory overflow")?;
    let capital_inventory = match (&sizing.account, reference_lot_range) {
        (Some(account), Some([_, maximum])) => {
            let authorized_capital = capital_authorization
                .map_or(account.equity, |(basis, _)| basis.eligible_equity(account.equity));
            let eligible = authorized_capital
                .saturating_sub(sizing.protected_product_atoms)
                .max(0);
            affordable_lots(
                contract,
                mark_price_atoms,
                lot,
                contract.limits.max_quantity / lot,
                eligible,
            )?
            .max(maximum)
        }
        (Some(_), None) | (None, None) => 0,
        (None, Some([_, maximum])) => maximum,
    };
    g.maximum_inventory_lots = if g.maximum_inventory_lots == 0 {
        capital_inventory.max(held_lots)
    } else {
        g.maximum_inventory_lots.max(held_lots)
    };
    sizing.resolved = candidates;
    sizing.mark_price_atoms = Some(mark_price_atoms);
    sizing.reference_lot_range = reference_lot_range;
    Ok(())
}

fn supported_order_lots(g: &Generator) -> std::collections::BTreeSet<i64> {
    let mut lots: std::collections::BTreeSet<_> = g
        .sizing
        .as_ref()
        .map(|sizing| sizing.resolved.iter().copied().collect())
        .unwrap_or_default();
    if let Some(joint) = &g.joint {
        for state in &joint.seed_catalog {
            for (_, side) in &state.sides {
                if let SideState::Order { total_lots, pending, .. } = side {
                    lots.insert(*total_lots);
                    if let OrderPending::Amend { new_total_lots, .. } = pending {
                        lots.insert(*new_total_lots);
                    }
                }
            }
            for command in &state.commands {
                match command.action {
                    CatalogCommandAction::Post { lots: value, .. }
                    | CatalogCommandAction::Reduce { lots: value, .. } => {
                        lots.insert(value);
                    }
                    CatalogCommandAction::Amend { total_lots: value, .. } => {
                        lots.insert(value);
                    }
                    CatalogCommandAction::Cancel { .. } => {}
                }
            }
        }
        if let Some(reduce) = &joint.reduce {
            lots.extend(reduce.scopes.iter().map(|scope| scope.order_lots));
        }
    }
    lots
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
    let sizes: std::collections::BTreeSet<_> = supported_order_lots(g)
        .into_iter()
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
            opposing_touch_distance: limit_distance,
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
    /// Authorized disposal duration after T.
    pub dispose_seconds: f64,
    /// Capacities; `end` is set to the disposal deadline.
    pub options: crate::joint::qvi::SparseOptions,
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

/// Source contract for reusing an already filtered posterior.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedLaw {
    pub time_origin_ns: u64,
    pub model: crate::joint::belief_qvi::Model,
    pub law: crate::joint::belief_qvi::JointLaw,
}
/// Stable identity includes every physical kernel/wealth/reset and notification
/// field, with structural mode identities substituted for ephemeral indices.
fn seed_event_identity(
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
        for mark in &mut flow.observations {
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
    let mut activation = law.activations_of(mode).collect::<Vec<_>>();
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
fn validate_seed_transport(g: &Generator, seed_map: &[usize], program: &Program) -> Result<()> {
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
                    || !branch.commands.is_empty()
                    || branch.order_keys.iter().any(Option::is_some)
            })
        {
            return Err("RequiresCausalRefilter: active posterior needs its original seed_law".into());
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
    let runtime = &program.joint;
    let law = &runtime.law;
    if fingerprint(&source.law.fifo)? != fingerprint(&law.fifo)?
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
    let seed = &runtime.rooted_window.seed;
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
    /// Limit distance in ticks beyond the opposing touch.
    pub opposing_touch_distance: i64,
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
}
impl ReduceScope {
    fn covers_inventory(&self, inventory: i64) -> bool {
        self.inventory_lots.signum() == inventory.signum()
            && (self.inventory_lots.unsigned_abs()
                ..=self.maximum_inventory_magnitude.unwrap_or(self.inventory_lots).unsigned_abs())
                .contains(&inventory.unsigned_abs())
    }

    fn limit_price(&self, generator: &Generator) -> Price {
        Price {
            axis: generator.best_price_axis(-self.side),
            offset_ticks: i64::from(self.side) * self.opposing_touch_distance,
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
            if scope.opposing_touch_distance < 0
                || ![-1, 1].contains(&scope.side)
                || scope.order_lots <= 0
                || !supported_order_lots(g).contains(&scope.order_lots)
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
    /// Fee schedule the model values fills, edge wealth and exits at when
    /// the contract carries no account fee schedule: a public no-account
    /// Shadow, whose contract must not claim an account rate. It is a
    /// declared modelling assumption carried by the release
    /// (`Program::declared_fee_schedule`, `FifoParameters::maker_fee_declared`)
    /// and never enters the contract or its hash; an account schedule always
    /// takes precedence, and Real requires one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_fee_schedule: Option<crate::contracts::FeeSchedule>,
    /// Absolute authorization end T (ns); the value window is
    /// `[T - window_seconds, T]`, earlier decisions use the far-horizon
    /// bounds.
    pub expires_ns: u64,
    pub window_seconds: f64,
    pub maximum_review_seconds: f64,
    /// Order slots per side.
    pub levels: usize,
    /// Independent unresolved-command capacity, including waiting DAG children.
    pub maximum_commands: usize,
    /// Capital-normalized quantity domain (Jacky 2026-11-17): the candidate
    /// sizes are derived from the authorized capital and the venue's legal
    /// quantity at the recorded official mark, never a fixed amount table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizing: Option<QuoteSizing>,
    pub maximum_inventory_lots: i64,
    /// Price offsets (ticks from the touch, 0 joins it, negative behind)
    /// a post may use.
    pub post_offsets: Vec<i64>,
    /// Book levels per side of the depth imbalance the Hawkes baseline
    /// conditions on (`Feature::DepthImbalance`), and its mesh points.
    pub imbalance_levels: usize,
    pub holdout_fraction: f64,
    /// Cumulative external depth in lots by tick distance, ordered [ask, bid].
    pub cumulative_depth_lots: [Vec<i64>; 2],
    /// Provenance of the ordinary exit cost (`exit_ticks`): fitted from the
    /// realized costs of real own disposal cycles, or NotIdentified.
    #[serde(default = "exit_cost_not_identified")]
    pub exit_cost: crate::joint::belief_qvi::LawProvenance,
    /// Provenance of the own command delays (`receipt_seconds`,
    /// `activation_seconds`): fitted from the round trips of real own
    /// commands, or NotIdentified (then their measured REST round trip sets
    /// lower bounds at calibration).
    #[serde(default = "command_delays_not_identified")]
    pub command_delays: crate::joint::belief_qvi::LawProvenance,
    pub receipt_seconds: f64,
    pub activation_seconds: f64,
    /// Largest share (0..1) an own order may hold of the book level it
    /// joins inside the supported action domain (§5.3).
    pub maximum_level_share: f64,
    /// Command latency hypotheses and their prior masses.
    pub hypotheses: Vec<ExecutionHypothesis>,
    /// Authorized loss resource in model money units.
    pub loss_budget: f64,
    pub exit_ticks: f64,
    /// z of the statistical perturbation.
    pub z: f64,
    pub recovery: ModelRecovery,
    pub support: SupportDomain,
    pub maximum_market_age_ns: u64,
    pub schema: Schema,
}
/// One own-execution parameter hypothesis (see `Generator::hypotheses`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionHypothesis {
    pub id: String,
    /// Multiplies declared physical activation and receipt delays. Local
    /// preparation/send transitions are authoritative deterministic facts.
    pub delay_multiplier: f64,
    pub prior: f64,
}
/// Identity of account-specific queue and latency parameters.
fn execution_coordinate(
    contract: &Contract,
    theta: &ExecutionHypothesis,
    receipt: f64,
    activation: f64,
) -> Result<String> {
    fingerprint(&(
        "own-command-delay-v2",
        contract,
        receipt,
        activation,
        theta.delay_multiplier,
    ))
}

fn exit_cost_not_identified() -> crate::joint::belief_qvi::LawProvenance {
    crate::joint::belief_qvi::LawProvenance::NotIdentified {
        reason: "no own disposal cycle has been fitted".into(),
    }
}
fn command_delays_not_identified() -> crate::joint::belief_qvi::LawProvenance {
    crate::joint::belief_qvi::LawProvenance::NotIdentified {
        reason: "no own command round trip has been fitted".into(),
    }
}
impl Generator {
    /// The laws this generator values with that real evidence has not
    /// identified, each with its stated reason.
    pub fn unidentified_laws(&self) -> Vec<String> {
        use crate::joint::belief_qvi::LawProvenance;
        let mut out = vec!["own execution: conditional queue service and cancellations lack fitted evidence".into()];
        let mut note = |name: &str, provenance: &LawProvenance| {
            if let LawProvenance::NotIdentified { reason } = provenance {
                out.push(format!("{name}: {reason}"));
            }
        };
        note("own command delays", &self.command_delays);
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
impl Generator {
    fn maker_lots(&self) -> impl Iterator<Item = &i64> {
        self.sizing
            .iter()
            .flat_map(|sizing| sizing.resolved.iter())
    }

    pub fn validate(&self) -> Result<()> {
        self.command_delays.validate()?;
        self.exit_cost.validate()?;
        let terminal_time =
            crate::joint::belief_qvi::model_time(self.time_origin_ns, self.expires_ns)?;
        let mut ids = std::collections::BTreeSet::new();
        let total: f64 = self.hypotheses.iter().map(|h| h.prior).sum();
        if self.hypotheses.is_empty()
            || self.hypotheses.iter().any(|h| {
                h.id.is_empty()
                    || !ids.insert(h.id.clone())
                    || !(h.delay_multiplier.is_finite() && h.delay_multiplier > 0.0)
                    || !(h.prior.is_finite() && h.prior > 0.0)
            })
            || (total - 1.0).abs() > 1e-9
        {
            return Err("invalid execution hypotheses".into());
        }
        let positive = |x: f64| x.is_finite() && x > 0.0;
        if self.levels == 0
            || self.maximum_commands == 0
            // A sized domain may be empty: no legal Maker order fits.
            || self.maker_lots().any(|l| *l <= 0)
            || self.maximum_inventory_lots < 0
            || (self.maximum_inventory_lots == 0 && self.sizing.is_none())
            || self.post_offsets.is_empty()
            || !super::market::valid_cumulative_depth(&self.cumulative_depth_lots)
            || self.imbalance_levels == 0
            || !positive(self.window_seconds)
            || !positive(self.maximum_review_seconds)
            || !positive(self.receipt_seconds)
            || !positive(self.activation_seconds)
            || !(self.maximum_level_share > 0.0 && self.maximum_level_share < 1.0)
            || self.activation_seconds > self.receipt_seconds
            // Receipt bins need not be singleton lots: sweep and excitation
            // partitions refine them without redefining the observed label.
            || self.schema.trade_lots.first().is_none_or(|q| *q < 2)
            || self.schema.trade_lots.windows(2).any(|w| w[1] <= w[0])
            || !(self.exit_ticks.is_finite() && self.exit_ticks >= 0.0)
            || !positive(self.z)
            || self.expires_ns == 0
            || terminal_time < self.window_seconds
            || !positive(self.loss_budget)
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
            FeatureObservation::ExternalDepth,
            FeatureObservation::Predicted { tolerance: 0.0 },
            FeatureObservation::Conditioned,
            FeatureObservation::ExternalDepth,
            FeatureObservation::ExternalDepth,
            // A Core resource, not a market measurement.
            FeatureObservation::Predicted { tolerance: 0.0 },
        ]);
        rules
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

/// The generator and fitted market law used to compile execution states.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerationRecipe {
    pub generator: Generator,
    pub market: MarketLaw,
}

/// What the generator takes from the fits.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketLaw {
    pub hawkes: Parameters,
    /// Variance per second (ticks²) of the official mark: the common
    /// factor of every live own order's edge.
    pub mark_variance: f64,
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
use crate::joint::belief_qvi::CommandEffect;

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
        order_lots: supported_order_lots(g).into_iter().collect(),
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
        let mut transport = CatalogTransport::from_state(self.state.clone());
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
    fn confirm(&mut self, index: usize) -> Result<()> {
        self.mutate(|transport| transport.confirm(index))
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
    command_receipt: crate::joint::belief_qvi::CommandReceipt,
    label: String,
    transition: Transition,
    rates: Vec<f64>,
    guard: Vec<(usize, CommandEffect)>,
}
#[derive(Clone)]
struct PhysicalTransition {
    label: String,
    transition: Transition,
    guard: Vec<(usize, CommandEffect)>,
    fills: Vec<(usize, i64, Option<usize>)>,
    probabilities: Vec<f64>,
    ioc: Option<(usize, usize, ReduceOutcome)>,
    amend_cancel: Option<(usize, usize)>,
    price_guard: Vec<crate::joint::belief_qvi::JointPriceGuard>,
}
impl PhysicalTransition {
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

/// Outgoing transitions of one execution state before assigning storage keys.
struct ModeDrafts {
    actions: Vec<ActionDraft>,
    progress: Vec<ProgressDraft>,
    physical: Vec<PhysicalTransition>,
    local: Vec<CatalogState>,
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
    // Seed bilateral and adjacent-level adjustments without taking the
    // Cartesian product of the two price/size lattices. Later reviews start
    // from the resulting portfolio and can resize either leg independently.
    if available >= 2 {
        let lots: Vec<_> = g.maker_lots().copied().collect();
        for (index, &size) in lots.iter().enumerate() {
            for side in [1, -1] {
                let free = g.levels.saturating_sub(live(mode, side).len());
                if free == 0 { continue; }
                let levels: Vec<_> = prices(side).collect();
                for (rank, price) in levels.iter().enumerate() {
                    let first = cmd(TemplateAction::Post { side, price: price.clone(), lots: size });
                    if free > 1 && let Some(next) = levels.get(rank + 1) {
                        add_plan(vec![first.clone(), cmd(TemplateAction::Post {
                            side, price: next.clone(), lots: size,
                        })])?;
                    }
                    if live(mode, -side).len() < g.levels && let Some(other) = prices(-side).nth(rank) {
                        let other_size = lots[lots.len() - 1 - index];
                        add_plan(vec![first, cmd(TemplateAction::Post {
                            side: -side, price: other, lots: other_size,
                        })])?;
                    }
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
fn local_destinations(mode: &CatalogMode) -> Result<Vec<CatalogState>> {
    use super::parametric::CatalogTransport;
    let mut destinations = Vec::new();
    for (index, command) in mode.commands.iter().enumerate() {
        let phases: &[CommandStatus] = match command.status {
            CommandStatus::Waiting if command.after_ack.is_empty() =>
                &[CommandStatus::Abandoned, CommandStatus::Prepared],
            CommandStatus::Waiting => &[CommandStatus::Abandoned],
            CommandStatus::Prepared => &[CommandStatus::Abandoned, CommandStatus::Attempted],
            CommandStatus::Attempted => &[CommandStatus::Unknown],
            _ => &[],
        };
        for &phase in phases {
            let mut transport = CatalogTransport::from_mode(mode);
            transport.local_phase(index, phase)?;
            destinations.push(transport.state);
        }
    }
    Ok(destinations)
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
                command_receipt: crate::joint::belief_qvi::CommandReceipt::Rejected(index),
                label: format!("rejected-{index}"),
                transition,
                rates,
                guard: vec![(index, CommandEffect::NotEffective)],
            });
            let mut success = Transition::new(g, mode);
            success.confirm(index)?;
            out.push(ProgressDraft {
                command_receipt: crate::joint::belief_qvi::CommandReceipt::Confirmed(index),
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
                command_receipt: crate::joint::belief_qvi::CommandReceipt::Confirmed(index),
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
fn completion_binding(
    g: &Generator,
    event: &PhysicalTransition,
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
fn amend_cancellation_transitions(g: &Generator, mode: &CatalogMode) -> Result<Vec<PhysicalTransition>> {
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
            PhysicalTransition {
                label: format!(
                    "amend-cancelled-{command}-{}",
                    if quantity_trigger {
                        "quantity"
                    } else {
                        "crossing"
                    }
                ),
                transition,
                guard: vec![(command, CommandEffect::NotEffective)],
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
            "post-only amendment terminal transitions",
        )?;
    }
    Ok(out)
}
fn terminal_physical_transitions(
    g: &Generator,
    mode: &CatalogMode,
) -> Result<Vec<PhysicalTransition>> {
    let joint = g
        .joint
        .as_ref()
        .ok_or("joint generation contract missing")?;
    let limit = joint.options.maximum_outcomes;
    let mut out = Vec::new();
    // Sweep rows are resolved at runtime by `live_sweep_jumps`, which reads
    // the branch execution state and the calibrated FIFO thresholds. The
    // runtime bindings materialize command outcomes from the current execution state.
    for event in amend_cancellation_transitions(g, mode)? {
        bounded_push(&mut out, event, limit, "joint physical transitions")?;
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
                    PhysicalTransition {
                        label: format!("ioc-{command}-{}", outcome.id),
                        transition,
                        guard: vec![(command, CommandEffect::Effective)],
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
                    "joint IOC transitions",
                )?;
            }
        }
    }
    Ok(out)
}
/// Check the shared sweep law independently of execution-state reachability.
fn validate_observed_sweep_law(joint: &JointGeneration, p: &Parameters) -> Result<()> {
    if !joint.maximum_sweep_jump_error.is_finite() || joint.maximum_sweep_jump_error <= 0.0 {
        return Err("invalid sweep jump tolerance".into());
    }
    if p.channels.len() != 2
        || p.beta.len() != 1
        || p.channels[0].kind != EventKind::ConsumeAsk
        || p.channels[1].kind != EventKind::ConsumeBid
    {
        return Err(
            "observed sweep requires buy/sell aggressor channels and one decay basis".into(),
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
            return Err("observed sweep lacks released nonzero-offset marks".into());
        }
    }
    Ok(())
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
    pub templates: Vec<Template>,
    pub order_price_fields: Vec<Affine>,
    pub command_price_fields: Vec<Option<Affine>>,
    /// Disposal action for this generated execution state.
    pub exit_rule: crate::joint::qvi_runtime::JointExitRule,
}

struct ModeRows {
    spec: ModeSpec,
    joint_wealth: Vec<JointWealthAttachment>,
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
    public_rates: Vec<Affine>,
    public_cells: Vec<Vec<Vec<super::hawkes::SweepCell>>>,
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
        let observed_hawkes = &market.hawkes;
        validate_observed_sweep_law(joint, observed_hawkes)?;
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
        let hawkes = super::shared::Shared::new(observed_hawkes.clone());
        let public_rates = (0..hawkes.channels.len())
            .map(|channel| channel_rate(g, &hawkes, channel)).collect::<Result<_>>()?;
        Ok(Self {
            generator: g,
            market,
            catalog,
            hawkes,
            public_rates,
            public_cells: super::hawkes::public_sweep_cells(observed_hawkes, &g.schema.trade_lots, joint.maximum_sweep_jump_error, joint.options.maximum_outcomes)?,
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
            physical: terminal_physical_transitions(g, mode)?,
            local: local_destinations(mode)?,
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
        let mut kernel = row.spec.into_mode();
        compiler.compile(
            &mut kernel,
            Some(&g.contract),
            g.contract.fee_schedule.as_ref().or(g.declared_fee_schedule.as_ref()),
            Attachments {
                wealth: row.joint_wealth.iter().collect(),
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
        let tick_lot = self.tick_lot;
        let units = g.contract.units();
        let lot = units.lot;
        let d = g.dimension();
        let h = g.hidden();
        let wealth = LinearWealth {
            tick_lot_value: tick_lot,
            mark_axis: g.mark_axis(),
        };
        let mut joint_wealth = Vec::new();
        let mut physical = Vec::new();
        let mut others = Vec::new();
        let mut interventions = Vec::new();
        let mut templates = Vec::new();
        let exit_rule = crate::joint::qvi_runtime::JointExitRule {
            mode: mi,
            // A frontier state has no compiled action, hence no exit rule.
            action_id: if !frontier {
                exit_action(mode, &drafts.actions)?
            } else {
                String::new()
            },
        };
        // Public quotes and depth change on their own source updates. Only
        // official Mark risk evolves continuously between those updates.
        let mut drift = vec![constant(0.0, d); d];
        for axis in [g.buy_memory(), g.sell_memory()] {
            drift[axis].coefficients[axis] = -self.hawkes.beta[0];
        }
        let variance = vec![constant(0.0, d); d];
        let mut loadings = vec![0.0; d];
        loadings[g.mark_axis()] = 1.0;
        let factors = vec![FactorSpec {
            loadings,
            variance: constant(law.mark_variance, d),
        }];
        let mut observations = Vec::new();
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
        let unit_rate = constant(1.0, d);
        for event in &drafts.physical {
            let (destination, name) = resolve(&event.transition.state)?;
            if let Some(state) = event.acknowledged_destination()? {
                resolve(&state)?;
            }
            let label = execution_label(&event.label, &name);
            let reset = event.transition.reset(g, destination);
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
                    weight: scaled(&unit_rate, *probability),
                    fills: fills.clone(),
                    settled_cash: constant(0.0, d),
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
            physical.push(PhysicalEventBinding {
                mode: mi,
                flow: FLOW.into(),
                label: label.clone(),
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
                price_guard: event.price_guard.clone(),
            });
        }
        for state in &drafts.local {
            resolve(state)?;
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
                command_receipt: Some(event.command_receipt),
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
        let spec = ModeSpec {
            resource_rank: (g.maximum_commands - mode.commands.len()) as u64,
            flows: vec![FlowSpec {
                id: FLOW.into(),
                hidden_rates: zeros(h, d),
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
            joint_wealth,
            bindings: GeneratedModeBindings {
                physical,
                others,
                interventions,
                templates,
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
        let descriptor = self.describe(state)?;
        let empty = ModeDrafts { actions: vec![], progress: vec![], physical: vec![], local: vec![] };
        let row = self.emit(address, &descriptor, empty, true, |_| {
            Err("a frontier row has no successor".into())
        })?;
        Ok(GeneratedMode { descriptor, kernel: row.spec.into_mode(), bindings: row.bindings })
    }

}

/// The rows a set of frontier states compiles to under a release's recipe.
pub struct FrontierExtension {
    /// The requested frontier addresses, compiled.
    pub compiled: Vec<(usize, GeneratedMode)>,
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
    sweep_states: &[CatalogState],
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
    for state in sweep_states {
        addresses.intern(state)?;
    }
    let mut compiled = Vec::with_capacity(frontier.len());
    for &address in frontier {
        let state = states.get(address).ok_or("frontier address outside the catalog")?.clone();
        // Terminal report destinations still use the declared receipt law.
        let mode = addresses.modes.get(address).ok_or("frontier address outside the catalog")?.clone();
        visit_terminal_targets(g, &mode, |next| addresses.intern(&next).map(|_| ()))?;
        let row = operator.compile_row(address, &state, |next| {
            let id = addresses.intern(next)?;
            Ok((id, addresses.modes[id].name.clone()))
        })?;
        compiled.push((address, row));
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

/// Assemble the static program for release calibration using the shared single-mode compiler.
pub fn program(g: &Generator, law: &MarketLaw, calibration_version: &str) -> Result<Program> {
    let joint = g
        .joint
        .as_ref()
        .ok_or("joint generation contract missing")?;
    let operator = GeneratedOperator::new(g, law)?;
    let observed_hawkes: &Parameters = &operator.hawkes;
    let end = operator.end;
    g.validate_joint_seed_prices()?;
    crate::joint::build_stage::enter("ProgramBuild");
    let mut catalog = seed_catalog(g)?;
    let seed_states = std::mem::take(&mut catalog.structured_modes);
    if joint.materialized_states < seed_states.len() {
        return Err("materialized state budget below the seed's own execution states".into());
    }
    let mut addresses = ModeAddresses::new(catalog, g.contract.units().lot, joint.options.maximum_states);
    let seed_map = seed_states.iter().map(|state| addresses.intern(state)).collect::<Result<Vec<_>>>()?;
    let seed_count = addresses.modes.len();
    let d = g.dimension();
    let h = g.hidden();
    let units = g.contract.units();
    let lot = units.lot;
    let tick_lot = operator.tick_lot;
    let mut specs = Vec::new();
    let mut joint_wealth = Vec::new();
    let mut physical = Vec::new();
    let mut others = Vec::new();
    let mut interventions = Vec::new();
    let mut templates = Vec::new();
    let mut order_price_fields = Vec::new();
    let mut command_price_fields = Vec::new();
    let mut exit_rules = Vec::new();
    let mut expanded = 0;
    let mut transitions = 0;
    while specs.len() < addresses.modes.len() {
        let mi = specs.len();
        let mode = addresses.modes[mi].clone();
        let frontier = mi >= seed_count
            && (mi >= joint.materialized_states || transitions >= joint.materialized_transitions);
        let drafts = if frontier {
            ModeDrafts { actions: vec![], progress: vec![], physical: vec![], local: vec![] }
        } else {
            visit_terminal_targets(g, &mode, |state| addresses.intern(&state).map(|_| ()))?;
            let drafts = operator.drafts(&mode)?;
            transitions += drafts.actions.len() + drafts.progress.len()
                + drafts.physical.len() + drafts.local.len();
            expanded += 1;
            drafts
        };
        let row = operator.emit(mi, &mode, drafts, frontier, |state| {
            let destination = addresses.intern(state)?;
            Ok((destination, addresses.modes[destination].name.clone()))
        })?;
        specs.push(row.spec);
        joint_wealth.extend(row.joint_wealth);
        physical.extend(row.bindings.physical);
        others.extend(row.bindings.others);
        interventions.extend(row.bindings.interventions);
        templates.extend(row.bindings.templates);
        order_price_fields.push(row.bindings.order_price_fields);
        command_price_fields.push(row.bindings.command_price_fields);
        if !frontier {
            exit_rules.push(row.bindings.exit_rule);
        }
    }
    crate::joint::build_stage::count("modes_expanded", expanded);
    crate::joint::build_stage::count("frontier", addresses.modes.len() - expanded);
    let ModeAddresses { catalog, modes, ids, .. } = addresses;
    drop(ids);
    let mode_signatures = modes.iter().map(|mode| mode.signature.clone()).collect();
    let mode_count = modes.len();
    let support_sha256 = fingerprint(&(
        &g.support,
        &g.schema,
        g.loss_budget,
        &g.post_offsets,
        g.levels,
        g.maximum_commands,
    ))?;
    let parameter_sha256 = fingerprint(&(
        observed_hawkes,
        &joint.reduce,
        &joint.path_risk,
        &joint.terminal_target_receipts,
        &joint.amend_cancellation,
    ))?;
    let memory_basis_sha256 = fingerprint(&(
        &observed_hawkes.beta,
        observed_hawkes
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
        branch.execution = Some(std::sync::Arc::new(mode_state(&modes[branch.state.mode])));
    }
    let mut source_labels = std::collections::BTreeSet::new();
    for (bins, prefix) in operator.public_cells.iter().zip(["tb", "ts"]) {
        for (bin, cells) in bins.iter().enumerate() {
            if !cells.is_empty() {
                source_labels.insert(format!("public:{prefix}:v{bin}"));
            }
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
    let mut program = Program {
        time_origin_ns: g.time_origin_ns,
        joint: crate::joint::qvi_runtime::JointRuntime {
            source_axes,
            law: crate::joint::belief_qvi::JointLaw {
                fifo: Some(super::market::FifoParameters {
                    flow: FLOW.into(),
                    rates: operator.public_rates.clone(),
                    cells: operator.public_cells.clone(),
                    tick_atoms: Some(g.contract.units().tick),
                    activation_rates: g.hypotheses.iter().map(|theta| 1.0 / (g.activation_seconds * theta.delay_multiplier)).collect(),
                    amend_activation_rates: joint.amend_cancellation.as_ref()
                        .map(|amend| amend.activation_rates_per_theta.clone()).unwrap_or_default(),
                    maker_fee_rate: g.contract.fee_schedule.as_ref().or(g.declared_fee_schedule.as_ref())
                        .ok_or("FIFO maker fee: neither an account fee schedule nor a declared Shadow assumption")?
                        .maker_fee_millibp as f64
                        / crate::contracts::FEE_RATE_DENOMINATOR as f64,
                    maker_fee_declared: g.contract.fee_schedule.is_none(),
                    wealth: LinearWealth { tick_lot_value: tick_lot, mark_axis: g.mark_axis() },
                    touch_axes: [g.best_price_axis(-1), g.best_price_axis(1)],
                    cumulative_depth_lots: g.cumulative_depth_lots.clone(),
                }),
                maximum_sweep_jump_error: joint.maximum_sweep_jump_error,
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
                local_execution: Default::default(),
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
                Some(crate::joint::qvi_runtime::JointExitContract {
                    dispose_until,
                    rules: exit_rules,
                    options: crate::joint::qvi::SparseOptions {
                        end: dispose_until,
                        ..generated.options.clone()
                    },
                })
            },
            rooted_window: crate::joint::qvi_runtime::RootedWindowContract {
                seconds: g.window_seconds,
                options: joint.options.clone(),
                seed,
            },
            recipe: GenerationRecipe {
                generator: g.clone(),
                market: law.clone(),
            },
        },
        execution: Some(Execution {
            maximum_slots: 2 * g.levels,
            maximum_commands: g.maximum_commands,
            templates,
            catalog: Some(catalog),
        }),
        identity: g.contract.identity.clone(),
        contract: Some(g.contract.clone()),
        declared_fee_schedule: g
            .contract
            .fee_schedule
            .is_none()
            .then(|| g.declared_fee_schedule.clone())
            .flatten(),
        feature_version: format!(
            "builder-v17:independent-order-prices{}+command-prices{}+hawkes-memory+depth-imbalance{}+mark+bbo",
            2 * g.levels,
            g.maximum_commands,
            g.imbalance_levels
        ),
        observation_version: "builder-v19:observed-depth+public-mark-wealth".into(),
        calibration_version: calibration_version.into(),
        dimension: d,
        hidden_states: h,
        hypotheses: g
            .hypotheses
            .iter()
            .map(|theta| {
                Ok(HiddenHypothesis {
                    execution_coordinate_sha256: Some(execution_coordinate(
                        &g.contract,
                        theta,
                        g.receipt_seconds,
                        g.activation_seconds,
                    )?),
                    id: theta.id.clone(),
                    parameter_sha256: parameter_sha256.clone(),
                    memory_basis_sha256: memory_basis_sha256.clone(),
                    memory_axes: vec![g.buy_memory(), g.sell_memory()],
                    support_sha256: support_sha256.clone(),
                })
            })
            .collect::<Result<Vec<_>>>()?,
        action_evidence_summaries: vec![],
        modes: specs,
        risk_budgets: vec![],
        joint_wealth,
        binding: Binding {
            features: g.features(),
            mode_signatures,
            observation: g.observation(),
        },
        baseline_action: FLOW.into(),
        expires_ns: g.expires_ns,
        maximum_review_seconds: g.maximum_review_seconds,
        edge_accounting: Some(EdgeAccounting {
            minimum_mark_ticks: g.support.minimum_official_mark as f64 / units.tick as f64,
            maximum_mark_ticks: g.support.maximum_official_mark as f64 / units.tick as f64,
        }),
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
    validate_seed_transport(g, &seed_map, &program)?;
    Ok(program)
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
        let mut totals = BTreeMap::new();
        for (key, &prior) in keys.iter().zip(&priors) {
            if !prior.is_finite() || prior < 0.0 {
                return Err("invalid execution prior".into());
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
        execution: None,
        inventory_atoms: Some(state.ledger.position),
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
        fifo_queue: [None; 2],
        next_priority: 0,
        accrued_wealth: 0.0,
        wealth_is_mean: false,
        accrued_wealth_bounds: crate::joint::qvi::cell_enclosure::Interval::point(0.0),
        maker_turnover: None,
        covariance: None,
    };
    let seed = JointPosterior {
        known_mode: 0,
        known_order_keys: vec![None; slots],
        known_commands: vec![],
        known_coordinates: coordinates,
        time,
        branches: vec![branch].into(),
        consumed: vec![],
        funding_settlements: vec![],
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
