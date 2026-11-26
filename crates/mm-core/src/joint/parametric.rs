//! Finite executable action templates use the same observed coordinates and
//! self-financing fill prices as the compiled action-conditioned model.
//!
//! # Execution modes
//!
//! The discrete mode of the continuous model is the authoritative execution
//! state: only the *active* orders (by side and rank, with their total,
//! filled quantity and pending command), the unresolved commands (by kind
//! and status) and, unless it is a bound feature, the inventory. Order and
//! command identities, generations and prices are not part of it: prices
//! are continuous coordinates (`Feature::SlotPrice`, `BestBid`, `BestAsk`)
//! and terminal orders and resolved commands drop out. A [`Catalog`]
//! enumerates every such state a release supports, so a release names a
//! finite and complete mode set and the first fill no longer leaves it.
//!
//! An observation whose batch also changes the execution state carries the
//! destination in its label: `"<base label>=><destination mode name>"`
//! ([`execution_label`]). A label without the separator keeps the mode.
use super::{
    compile::Program,
    control::{Action, Command, Plan},
    market::OrderKey,
    qvi,
    qvi_runtime::Feature,
};
use crate::{
    Result,
    engine::{CommandStatus, State},
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub side: i8,
    pub index: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub axis: usize,
    pub offset_ticks: i64,
}
impl Price {
    /// The order price in ticks. On an axis bound to
    /// [`Feature::QuoteEdge`] the price is the authoritative best price of
    /// that side in the canonical book plus the offset (the edge coordinate
    /// itself is relative to the mark, not a price); on any other axis it is
    /// the coordinate plus the offset.
    fn resolve(&self, information: &qvi::State, book: Option<(i8, &State)>) -> Result<i64> {
        let Some((side, state)) = book else {
            return self.at(information);
        };
        let tick = state.config.contract.units().tick;
        let best = if side > 0 {
            state.book.bids.last_key_value()
        } else {
            state.book.asks.first_key_value()
        }
        .map(|(p, _)| *p)
        .ok_or("template price: canonical best price missing")?;
        if state.book.invalid.is_some() || best % tick != 0 {
            return Err("template price: canonical book invalid or off the tick grid".into());
        }
        let price = (best / tick)
            .checked_add(self.offset_ticks)
            .ok_or("template price overflow")?;
        if price <= 0 {
            return Err("nonpositive instantiated template price".into());
        }
        Ok(price)
    }
    fn at(&self, state: &qvi::State) -> Result<i64> {
        let x = *state
            .coordinates
            .get(self.axis)
            .ok_or("template price coordinate absent")?;
        if !x.is_finite() || x.fract() != 0. || x.abs() > 9_007_199_254_740_991. {
            return Err("template price coordinate is not an exact integer tick".into());
        }
        let price = (x as i64)
            .checked_add(self.offset_ticks)
            .ok_or("template price overflow")?;
        if price <= 0 {
            return Err("nonpositive instantiated template price".into());
        }
        Ok(price)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum TemplateAction {
    Post {
        side: i8,
        price: Price,
        lots: i64,
    },
    Cancel {
        slot: Slot,
    },
    Amend {
        slot: Slot,
        price: Price,
        total_lots: i64,
    },
    Reduce {
        side: i8,
        lots: i64,
        price: Price,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WealthLink {
    pub mode: usize,
    pub flow: String,
    pub label: String,
    pub path: usize,
    pub fill: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateCommand {
    /// Indices of earlier commands in this template. These are confirmation
    /// dependencies, not send order; waiting children retain their exact action.
    pub after_ack: Vec<usize>,
    pub action: TemplateAction,
    pub wealth_links: Vec<WealthLink>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    pub mode: usize,
    pub action_id: String,
    pub commands: Vec<TemplateCommand>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    pub maximum_slots: usize,
    pub maximum_commands: usize,
    pub templates: Vec<Template>,
    /// The finite execution mode set. Required by the release path for any
    /// program that can send a command (`compile::Program::compile_release`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<Catalog>,
}
/// The authoritative pre-activation submitted price, separate from the Core's
/// conservative amend reservation price. Unknown intent remains unresolved.
pub fn known_order_price(state: &State, id: u64) -> Result<i64> {
    let order = state
        .orders
        .get(&id)
        .ok_or("known order price target absent")?;
    let mut price = None;
    for intent in state.commands.values() {
        if !matches!(
            intent.status,
            CommandStatus::Prepared | CommandStatus::Attempted | CommandStatus::Unknown
        ) {
            continue;
        }
        if let Action::Amend { key, .. } = &intent.command.action {
            if key.id == id && key.generation == order.generation {
                let previous = intent
                    .previous_price
                    .ok_or("unresolved amendment lacks prior submitted price")?;
                if price.replace(previous).is_some() {
                    return Err(
                        "multiple unresolved amendments compete for one generation price".into(),
                    );
                }
            }
        }
    }
    let price = price.unwrap_or(order.price);
    if price <= 0 || price % state.config.contract.units().tick != 0 {
        return Err("known submitted price invalid or off tick".into());
    }
    Ok(price)
}
/// Separator between the base label and the destination mode name of an
/// observation that changes the execution state.
pub const EXECUTION_LABEL_SEPARATOR: &str = "=>";
/// Label of a received batch `base` that moved the execution state to the
/// catalog mode named `destination`.
pub fn execution_label(base: &str, destination: &str) -> String {
    format!("{base}{EXECUTION_LABEL_SEPARATOR}{destination}")
}
/// Generator of the finite execution mode set.
///
/// Each entry in `sides` is one ordered logical slot. Repeating a side
/// declares multiple slots on that side; ranks follow deterministic engine
/// order identity. The inventory is carried by the mode (not a bound
/// feature) within `[minimum_inventory_lots, maximum_inventory_lots]`, and
/// the in-flight command statuses `Waiting`, `Prepared` and `Attempted`. A command
/// that times out (`Unknown`) already halts the kernel for
/// reconciliation; its state is outside the catalog, so the model reports
/// it as unsupported and adds no risk.
///
/// Per slot and order total `T` lots the states include: empty; an unresolved
/// command whose order already completed; an order placed and not yet sent
/// (`f = 0`); placed and sent, resting, or with a waiting/prepared/attempted
/// cancel for every filled quantity `0 <= f < T`. Unknown commands remain
/// outside the supported catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    /// One entry per logical order slot; 1 buys (bid), -1 sells (ask).
    /// Repeated sides allocate multiple ranked slots to that side.
    pub sides: Vec<i8>,
    /// Order totals represented by the catalog, including seed and IOC quantities.
    pub order_lots: Vec<i64>,
    /// Capital-constrained domain at the release reference mark. Live filters
    /// still apply to each price and to the aggregate Core command prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_maker_lot_range: Option<[i64; 2]>,
    pub minimum_inventory_lots: i64,
    pub maximum_inventory_lots: i64,
    /// Calibrated reachable execution states; avoids materializing the
    /// full Cartesian product of every layer and command status.
    pub structured_modes: Vec<CatalogState>,
    /// Modes derived for one lot (`modes_shared`). Not part of the catalog's
    /// value: skipped on the wire, equal to any other, empty in a clone.
    #[serde(skip)]
    pub derived: DerivedModes,
}
/// Derived from the released execution states. The index uses the same
/// inventory, slot and command projection as the wire signature.
#[derive(Debug, Default)]
pub struct DerivedModes(std::sync::OnceLock<std::sync::Arc<DerivedCatalog>>);

type ExecutionModeIndex = std::collections::HashMap<ExecutionModeKey, usize>;
type TemplateIndex<'a> = std::collections::HashMap<(usize, &'a str), &'a Template>;

#[derive(Debug)]
struct DerivedCatalog {
    lot: i64,
    shape: [usize; 3],
    modes: std::sync::Arc<[CatalogMode]>,
    by_state: ExecutionModeIndex,
}

impl Clone for DerivedModes {
    fn clone(&self) -> Self {
        Self::default()
    }
}
impl PartialEq for DerivedModes {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for DerivedModes {}
/// Kind of an unresolved command in an execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Hash)]
pub enum CommandKind {
    Post,
    Cancel,
    Amend,
    Reduce,
}
impl CommandKind {
    fn name(self) -> &'static str {
        match self {
            CommandKind::Post => "post",
            CommandKind::Cancel => "cancel",
            CommandKind::Amend => "amend",
            CommandKind::Reduce => "reduce",
        }
    }
}
/// Order identity relative to the current execution state. Active ranks follow
/// authoritative order identity within a side; absent identities are ranked
/// among the distinct non-active orders named by unresolved commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(deny_unknown_fields)]
pub enum CatalogOrderRef {
    Active { side: i8, index: usize },
    Absent { index: usize },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(deny_unknown_fields)]
pub enum CatalogCommandAction {
    Post {
        order: CatalogOrderRef,
        side: i8,
        lots: i64,
    },
    Cancel {
        order: CatalogOrderRef,
        side: i8,
        generation_offset: i64,
    },
    Amend {
        order: CatalogOrderRef,
        side: i8,
        generation_offset: i64,
        new_generation_offset: i64,
        total_lots: i64,
    },
    Reduce {
        order: CatalogOrderRef,
        side: i8,
        lots: i64,
        limit: bool,
    },
}
impl CatalogCommandAction {
    pub fn side(&self) -> i8 {
        match self {
            Self::Post { side, .. }
            | Self::Cancel { side, .. }
            | Self::Amend { side, .. }
            | Self::Reduce { side, .. } => *side,
        }
    }
    pub fn order(&self) -> &CatalogOrderRef {
        match self {
            Self::Post { order, .. }
            | Self::Cancel { order, .. }
            | Self::Amend { order, .. }
            | Self::Reduce { order, .. } => order,
        }
    }
    pub fn has_price(&self) -> bool {
        matches!(
            self,
            Self::Post { .. } | Self::Amend { .. } | Self::Reduce { limit: true, .. }
        )
    }
}
/// Unresolved commands in ascending original command-identity order. Absolute
/// identities are discarded; their relative creation order and dependency DAG
/// remain. A confirmed dependency is already satisfied and is omitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(deny_unknown_fields)]
pub struct CatalogCommand {
    pub action: CatalogCommandAction,
    pub status: CommandStatus,
    pub after_ack: Vec<usize>,
}
fn validate_dependencies(index: usize, dependencies: &[usize]) -> Result<()> {
    if dependencies.iter().any(|d| *d >= index)
        || dependencies.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err("command dependencies must be sorted unique preceding indices".into());
    }
    Ok(())
}
impl Template {
    pub fn validate_dependencies(&self) -> Result<()> {
        for (index, command) in self.commands.iter().enumerate() {
            validate_dependencies(index, &command.after_ack)?;
        }
        Ok(())
    }
}
/// Pending command of an active order in an execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum OrderPending {
    Resting,
    Place(CommandStatus),
    Cancel(CommandStatus),
    Amend {
        status: CommandStatus,
        new_total_lots: i64,
    },
    Reduce(CommandStatus),
}
/// Execution state of one side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(deny_unknown_fields)]
pub enum SideState {
    Empty,
    /// No active order, and an unresolved command whose order already
    /// completed (filled before its receipt).
    Orphan(CommandKind, CommandStatus),
    Order {
        total_lots: i64,
        filled_lots: i64,
        pending: OrderPending,
        reduce_only: bool,
    },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogState {
    pub inventory_lots: i64,
    pub sides: Vec<(i8, SideState)>,
    pub commands: Vec<CatalogCommand>,
}
pub(super) fn physical_quantity(
    state: SideState,
    command: Option<usize>,
    effective: bool,
) -> (i64, Option<usize>) {
    let SideState::Order {
        total_lots,
        filled_lots,
        pending,
        ..
    } = state
    else {
        return (0, None);
    };
    let (total, result) = match pending {
        OrderPending::Place(CommandStatus::Attempted | CommandStatus::Unknown) if effective => {
            (total_lots, None)
        }
        OrderPending::Place(_) | OrderPending::Reduce(_) => (0, None),
        OrderPending::Cancel(CommandStatus::Attempted | CommandStatus::Unknown) if effective => {
            (0, None)
        }
        OrderPending::Amend { new_total_lots, .. } if effective => {
            (new_total_lots, command)
        }
        _ => (total_lots, None),
    };
    ((total - filled_lots).max(0), result)
}
impl SideState {
    /// Maximum physical remainder while an unresolved amendment may take effect.
    pub(super) fn remaining_bound(&self) -> i64 {
        match self {
            Self::Order {
                total_lots,
                filled_lots,
                pending,
                ..
            } => {
                let total = match pending {
                    OrderPending::Amend { new_total_lots, .. } => {
                        (*total_lots).max(*new_total_lots)
                    }
                    _ => *total_lots,
                };
                (total - filled_lots).max(0)
            }
            _ => 0,
        }
    }
    /// The unresolved command of this slot state, if any.
    pub fn command(&self) -> Option<(CommandKind, CommandStatus)> {
        match self {
            SideState::Empty
            | SideState::Order {
                pending: OrderPending::Resting,
                ..
            } => None,
            SideState::Orphan(kind, status) => Some((*kind, *status)),
            SideState::Order {
                pending: OrderPending::Place(status),
                ..
            } => Some((CommandKind::Post, *status)),
            SideState::Order {
                pending: OrderPending::Cancel(status),
                ..
            } => Some((CommandKind::Cancel, *status)),
            SideState::Order {
                pending: OrderPending::Amend { status, .. },
                ..
            } => Some((CommandKind::Amend, *status)),
            SideState::Order {
                pending: OrderPending::Reduce(status),
                ..
            } => Some((CommandKind::Reduce, *status)),
        }
    }
    fn name(&self) -> String {
        let status_name = |s: &CommandStatus| format!("{s:?}").to_lowercase();
        match self {
            SideState::Empty => "empty".into(),
            SideState::Orphan(CommandKind::Post, CommandStatus::Waiting) => "post-waiting".into(),
            SideState::Orphan(kind, s) => format!("done+{}-{}", kind.name(), status_name(s)),
            SideState::Order {
                total_lots,
                filled_lots,
                pending,
                reduce_only,
            } => {
                let pending = match pending {
                    OrderPending::Resting => "resting".into(),
                    OrderPending::Place(s) => format!("place-{}", status_name(s)),
                    OrderPending::Cancel(s) => format!("cancel-{}", status_name(s)),
                    OrderPending::Amend {
                        status,
                        new_total_lots,
                    } => format!("amend-{new_total_lots}-{}", status_name(status)),
                    OrderPending::Reduce(s) => format!("reduce-{}", status_name(s)),
                };
                let role = if *reduce_only { "reduce" } else { "maker" };
                format!("{filled_lots}/{total_lots}-{role}-{pending}")
            }
        }
    }
}
/// One mode of a catalog: its name (used in execution labels), its
/// signature (what [`Execution::signature`] returns for a matching
/// engine state) and its contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogMode {
    pub name: String,
    pub signature: String,
    pub inventory_lots: i64,
    /// One entry per catalog side, in catalog order.
    pub sides: Vec<(i8, SideState)>,
    pub commands: Vec<CatalogCommand>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogPriceSource {
    OrderSlot(usize),
    Command(usize),
    /// A frozen price of a new command in the appended request bundle.
    NewCommand(usize),
}
fn catalog_order_ref_mut(action: &mut CatalogCommandAction) -> &mut CatalogOrderRef {
    match action {
        CatalogCommandAction::Post { order, .. }
        | CatalogCommandAction::Cancel { order, .. }
        | CatalogCommandAction::Amend { order, .. }
        | CatalogCommandAction::Reduce { order, .. } => order,
    }
}
pub fn catalog_order_slot(state: &CatalogState, reference: &CatalogOrderRef) -> Option<usize> {
    if let CatalogOrderRef::Active { side, index } = reference {
        state
            .sides
            .iter()
            .enumerate()
            .filter(|(_, (s, v))| s == side && matches!(v, SideState::Order { .. }))
            .nth(*index)
            .map(|(i, _)| i)
    } else {
        None
    }
}
pub fn catalog_mode_state(mode: &CatalogMode) -> CatalogState {
    CatalogState {
        inventory_lots: mode.inventory_lots,
        sides: mode.sides.clone(),
        commands: mode.commands.clone(),
    }
}
#[derive(Clone)]
pub struct CatalogTransport {
    pub state: CatalogState,
    pub destination_slots: Vec<Option<usize>>,
    pub destination_commands: Vec<Option<usize>>,
    pub order_price_sources: Vec<Option<CatalogPriceSource>>,
    pub command_price_sources: Vec<Option<CatalogPriceSource>>,
}
impl CatalogTransport {
    pub fn from_mode(mode: &CatalogMode) -> Self {
        Self::from_state(catalog_mode_state(mode))
    }

    pub(super) fn from_state(state: CatalogState) -> Self {
        let destination_slots: Vec<_> = state.sides.iter().enumerate().map(|(slot, (_, order))| {
            matches!(order, SideState::Order { .. }).then_some(slot)
        }).collect();
        Self {
            order_price_sources: destination_slots.iter()
                .map(|slot| slot.map(CatalogPriceSource::OrderSlot)).collect(),
            destination_slots,
            destination_commands: (0..state.commands.len()).map(Some).collect(),
            command_price_sources: state.commands.iter().enumerate()
                .map(|(i, command)| command.action.has_price().then_some(CatalogPriceSource::Command(i))).collect(),
            state,
        }
    }

    pub(super) fn apply_sweep(&mut self, side: i8, fills: &[(usize, i64, Option<usize>)]) -> Result<()> {
        for &(slot, lots, command) in fills {
            let (order_side, order) = self.state.sides.get(slot).ok_or("sweep order absent")?;
            let (remaining, _) = physical_quantity(*order, command, command.is_some() ||
                matches!(order, SideState::Order { pending: OrderPending::Place(_), .. }));
            if *order_side != side || lots <= 0 || lots > remaining {
                return Err("sweep fill exceeds executable volume".into());
            }
            self.state.inventory_lots = self.state.inventory_lots
                .checked_add(i64::from(side) * lots).ok_or("fill inventory overflow")?;
            if lots == remaining {
                self.remove_order(slot)?;
            } else if let SideState::Order { filled_lots, .. } = &mut self.state.sides[slot].1 {
                *filled_lots = filled_lots.checked_add(lots).ok_or("cumulative fill overflow")?;
            }
        }
        self.normalize();
        Ok(())
    }
    fn next_order_slot(&mut self, side: i8) -> usize {
        if let Some(slot) = self.state.sides.iter().position(|&(s, state)| s == side && state == SideState::Empty) {
            return slot;
        }
        let slot = self.state.sides.len();
        self.state.sides.push((side, SideState::Empty));
        self.destination_slots.push(None);
        self.order_price_sources.push(None);
        slot
    }

    /// Add the exact known request bundle after resolving its stable order
    /// identities separately in this physical branch. Dependencies index the
    /// combined old/new command vector; frozen prices use bundle-local indices.
    pub fn append_commands(&mut self, commands: &[CatalogCommand]) -> Result<()> {
        let base = self.state.commands.len();
        for (index, command) in commands.iter().enumerate() {
            validate_dependencies(base + index, &command.after_ack)?;
            if !matches!(
                command.status,
                CommandStatus::Waiting | CommandStatus::Prepared
            ) || !command.after_ack.is_empty() && command.status != CommandStatus::Waiting
            {
                return Err("appended request has illegal initial command phase".into());
            }
            let price = command
                .action
                .has_price()
                .then_some(CatalogPriceSource::NewCommand(index));
            if command.status == CommandStatus::Prepared {
                match &command.action {
                    CatalogCommandAction::Post { order, side, lots }
                    | CatalogCommandAction::Reduce {
                        order, side, lots, ..
                    } => {
                        let rank = self
                            .state
                            .sides
                            .iter()
                            .filter(|(s, state)| {
                                s == side && matches!(state, SideState::Order { .. })
                            })
                            .count();
                        if *order
                            != (CatalogOrderRef::Active {
                                side: *side,
                                index: rank,
                            })
                            || *lots <= 0
                        {
                            return Err(
                                "new prepared order must append its side identity rank".into()
                            );
                        }
                        let slot = self.next_order_slot(*side);
                        let reduce = matches!(command.action, CatalogCommandAction::Reduce { .. });
                        self.state.sides[slot].1 = SideState::Order {
                            total_lots: *lots,
                            filled_lots: 0,
                            pending: if reduce {
                                OrderPending::Reduce(CommandStatus::Prepared)
                            } else {
                                OrderPending::Place(CommandStatus::Prepared)
                            },
                            reduce_only: reduce,
                        };
                        self.destination_slots[slot] = None;
                        self.order_price_sources[slot] = price;
                    }
                    CatalogCommandAction::Cancel { order, .. }
                    | CatalogCommandAction::Amend { order, .. } => {
                        if let Some(slot) = catalog_order_slot(&self.state, order) {
                            let SideState::Order { pending, .. } = &mut self.state.sides[slot].1
                            else {
                                return Err("appended target is not an active order".into());
                            };
                            if *pending != OrderPending::Resting {
                                return Err(
                                    "appended command targets an unresolved order operation".into(),
                                );
                            }
                            *pending = match command.action {
                                CatalogCommandAction::Cancel { .. } => {
                                    OrderPending::Cancel(CommandStatus::Prepared)
                                }
                                CatalogCommandAction::Amend { total_lots, .. }
                                    if total_lots > 0 =>
                                {
                                    OrderPending::Amend {
                                        status: CommandStatus::Prepared,
                                        new_total_lots: total_lots,
                                    }
                                }
                                _ => return Err("appended amendment total must be positive".into()),
                            };
                        } else if !matches!(order, CatalogOrderRef::Absent { .. }) {
                            return Err("appended request target rank absent".into());
                        }
                    }
                }
            }
            self.state.commands.push(command.clone());
            self.destination_commands.push(None);
            self.command_price_sources.push(price);
        }
        self.normalize();
        Ok(())
    }
    /// Transport fixed prices after a physical fill or observed local/receipt
    /// transition. Every destination price field is one explicit absolute-tick
    /// coordinate; no missing price becomes an observed zero.
    pub fn price_reset(
        &self,
        law: &super::belief_qvi::JointLaw,
        source_mode: usize,
        destination_mode: usize,
        dimension: usize,
    ) -> Result<super::belief_qvi::Reset> {
        self.price_reset_with_new(law, source_mode, destination_mode, dimension, &[])
    }
    pub fn price_reset_with_new(
        &self,
        law: &super::belief_qvi::JointLaw,
        source_mode: usize,
        destination_mode: usize,
        dimension: usize,
        new_prices: &[super::belief_qvi::Affine],
    ) -> Result<super::belief_qvi::Reset> {
        use super::belief_qvi::{Affine, Reset};
        let source_order = law
            .order_price_fields
            .get(source_mode)
            .ok_or("source order price fields absent")?;
        let source_commands = law
            .command_price_fields
            .get(source_mode)
            .ok_or("source command price fields absent")?;
        let destination_order = law
            .order_price_fields
            .get(destination_mode)
            .ok_or("destination order price fields absent")?;
        let destination_commands = law
            .command_price_fields
            .get(destination_mode)
            .ok_or("destination command price fields absent")?;
        let axis_of = |field: &Affine| -> Result<Option<usize>> {
            if field.coefficients.len() != dimension
                || field.intercept != 0.0
                || !field.nonlinear.is_empty()
            {
                return Err("catalog price field is not a direct coordinate".into());
            }
            let mut axis = None;
            for (i, value) in field.coefficients.iter().enumerate() {
                if *value != 0.0 {
                    if *value != 1.0 || axis.replace(i).is_some() {
                        return Err("catalog price field has multiple/nonunit coordinates".into());
                    }
                }
            }
            Ok(axis)
        };
        let mut reset = Reset {
            mode: destination_mode,
            scale: vec![1.0; dimension],
            shift: vec![0.0; dimension],
            couplings: vec![vec![0.0; dimension]; dimension],
        };
        for field in source_order
            .iter()
            .chain(source_commands.iter().filter_map(Option::as_ref))
        {
            if let Some(axis) = axis_of(field)? {
                reset.scale[axis] = 0.0;
            }
        }
        let source = |reference: CatalogPriceSource| -> Result<&Affine> {
            match reference {
                CatalogPriceSource::OrderSlot(slot) => source_order
                    .get(slot)
                    .ok_or_else(|| "price transport source order absent".into()),
                CatalogPriceSource::Command(index) => source_commands
                    .get(index)
                    .and_then(Option::as_ref)
                    .ok_or_else(|| "price transport source command absent".into()),
                CatalogPriceSource::NewCommand(index) => new_prices
                    .get(index)
                    .ok_or_else(|| "frozen appended command price absent".into()),
            }
        };
        let mut assign = |target: &Affine, reference: Option<CatalogPriceSource>| -> Result<()> {
            let Some(axis) = axis_of(target)? else {
                return if reference.is_none() {
                    Ok(())
                } else {
                    Err("active destination price field missing".into())
                };
            };
            let field = source(reference.ok_or("active destination price source missing")?)?;
            reset.scale[axis] = 0.0;
            reset.shift[axis] = field.intercept;
            reset.couplings[axis] = field.coefficients.clone();
            Ok(())
        };
        if self.order_price_sources.len() != destination_order.len()
            || self.command_price_sources.len() != destination_commands.len()
        {
            return Err("price transport dimension mismatch".into());
        }
        for (target, reference) in destination_order.iter().zip(&self.order_price_sources) {
            assign(target, *reference)?;
        }
        for (target, reference) in destination_commands.iter().zip(&self.command_price_sources) {
            if let Some(target) = target {
                assign(target, *reference)?;
            } else if reference.is_some() {
                return Err("priced command lost its destination field".into());
            }
        }
        Ok(reset.canonical())
    }
    pub fn remove_order(&mut self, slot: usize) -> Result<()> {
        let side = self.state.sides[slot].0;
        let rank = self.state.sides[..slot]
            .iter()
            .filter(|(s, v)| *s == side && matches!(v, SideState::Order { .. }))
            .count();
        let absent = self
            .state
            .commands
            .iter()
            .filter_map(|c| match c.action.order() {
                CatalogOrderRef::Absent { index } => Some(index + 1),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        for command in &mut self.state.commands {
            if let CatalogOrderRef::Active { side: s, index } =
                catalog_order_ref_mut(&mut command.action)
            {
                if *s == side {
                    if *index == rank {
                        *catalog_order_ref_mut(&mut command.action) =
                            CatalogOrderRef::Absent { index: absent };
                    } else if *index > rank {
                        *index -= 1;
                    }
                }
            }
        }
        self.state.sides[slot].1 = SideState::Empty;
        self.destination_slots[slot] = None;
        self.order_price_sources[slot] = None;
        Ok(())
    }
    pub fn normalize(&mut self) {
        for side in [1, -1] {
            let positions: Vec<_> = self
                .state
                .sides
                .iter()
                .enumerate()
                .filter(|(_, (s, _))| *s == side)
                .map(|(i, _)| i)
                .collect();
            let occupied: Vec<_> = positions
                .iter()
                .copied()
                .filter(|i| matches!(self.state.sides[*i].1, SideState::Order { .. }))
                .map(|i| {
                    (
                        self.state.sides[i].1,
                        self.destination_slots[i],
                        self.order_price_sources[i].clone(),
                    )
                })
                .collect();
            for (rank, slot) in positions.iter().enumerate() {
                if let Some((state, origin, price)) = occupied.get(rank) {
                    self.state.sides[*slot].1 = *state;
                    self.destination_slots[*slot] = *origin;
                    self.order_price_sources[*slot] = price.clone();
                } else {
                    self.state.sides[*slot].1 = SideState::Empty;
                    self.destination_slots[*slot] = None;
                    self.order_price_sources[*slot] = None;
                }
            }
        }
        let mut ids = Vec::new();
        for command in &mut self.state.commands {
            if let CatalogOrderRef::Absent { index } = catalog_order_ref_mut(&mut command.action) {
                let rank = ids.iter().position(|i| i == index).unwrap_or_else(|| {
                    ids.push(*index);
                    ids.len() - 1
                });
                *index = rank;
            }
        }
    }
    pub(super) fn local_phase(&mut self, command: usize, status: CommandStatus) -> Result<()> {
        let intent = self.state.commands.get(command).ok_or("local command absent")?;
        match (intent.status, status) {
            (CommandStatus::Waiting, CommandStatus::Prepared) if intent.after_ack.is_empty() => self.prepare(command)?,
            (CommandStatus::Prepared, CommandStatus::Attempted) | (CommandStatus::Attempted, CommandStatus::Unknown) => self.set_status(command, status)?,
            (CommandStatus::Waiting | CommandStatus::Prepared, CommandStatus::Abandoned) => self.abandon(command)?,
            _ => return Err("unsupported local command phase transition".into()),
        }
        self.normalize();
        Ok(())
    }

    pub fn set_status(&mut self, index: usize, status: CommandStatus) -> Result<()> {
        self.state.commands[index].status = status;
        let action = self.state.commands[index].action.clone();
        if let Some(slot) = catalog_order_slot(&self.state, action.order()) {
            if let SideState::Order { pending, .. } = &mut self.state.sides[slot].1 {
                *pending = match action {
                    CatalogCommandAction::Post { .. } => OrderPending::Place(status),
                    CatalogCommandAction::Cancel { .. } => OrderPending::Cancel(status),
                    CatalogCommandAction::Amend { total_lots, .. } => OrderPending::Amend {
                        status,
                        new_total_lots: total_lots,
                    },
                    CatalogCommandAction::Reduce { .. } => OrderPending::Reduce(status),
                };
            }
        }
        Ok(())
    }
    pub fn prepare(&mut self, index: usize) -> Result<()> {
        let action = self.state.commands[index].action.clone();
        if !self.state.commands[index].after_ack.is_empty() {
            return Err("preparing command with unresolved dependency".into());
        }
        match action {
            CatalogCommandAction::Post { order, side, lots }
            | CatalogCommandAction::Reduce {
                order, side, lots, ..
            } => {
                if matches!(order, CatalogOrderRef::Absent { .. }) {
                    self.normalize();
                    let slot = self.next_order_slot(side);
                    let rank = self
                        .state
                        .sides
                        .iter()
                        .filter(|(s, v)| *s == side && matches!(v, SideState::Order { .. }))
                        .count();
                    let reduce = matches!(
                        self.state.commands[index].action,
                        CatalogCommandAction::Reduce { .. }
                    );
                    self.state.sides[slot].1 = SideState::Order {
                        total_lots: lots,
                        filled_lots: 0,
                        pending: if reduce {
                            OrderPending::Reduce(CommandStatus::Prepared)
                        } else {
                            OrderPending::Place(CommandStatus::Prepared)
                        },
                        reduce_only: reduce,
                    };
                    for c in &mut self.state.commands {
                        if c.action.order() == &order {
                            *catalog_order_ref_mut(&mut c.action) =
                                CatalogOrderRef::Active { side, index: rank };
                        }
                    }
                    self.destination_slots[slot] = None;
                    self.order_price_sources[slot] = self.command_price_sources[index].clone();
                }
            }
            _ => {}
        }
        self.set_status(index, CommandStatus::Prepared)
    }
    /// Undo only unsent intent reservations. A failed dependency abandons its
    /// unsent children; this is not a venue rejection or an execution effect.
    pub fn abandon(&mut self, index: usize) -> Result<()> {
        let command = self
            .state
            .commands
            .get(index)
            .ok_or("abandoned catalog command absent")?
            .clone();
        if !matches!(
            command.status,
            CommandStatus::Waiting | CommandStatus::Prepared
        ) {
            return Err("cannot abandon an attempted command".into());
        }
        let mut removed = std::collections::BTreeSet::from([index]);
        for i in index + 1..self.state.commands.len() {
            if self.state.commands[i]
                .after_ack
                .iter()
                .any(|d| removed.contains(d))
            {
                if self.state.commands[i].status != CommandStatus::Waiting {
                    return Err("active child has failed unresolved predecessor".into());
                }
                removed.insert(i);
            }
        }
        if command.status == CommandStatus::Prepared {
            if let Some(slot) = catalog_order_slot(&self.state, command.action.order()) {
                match command.action {
                    CatalogCommandAction::Post { .. } | CatalogCommandAction::Reduce { .. } => {
                        self.remove_order(slot)?
                    }
                    CatalogCommandAction::Cancel { .. } | CatalogCommandAction::Amend { .. } => {
                        if let SideState::Order { pending, .. } = &mut self.state.sides[slot].1 {
                            *pending = OrderPending::Resting;
                        }
                    }
                }
            }
        }
        let mapping: Vec<_> = (0..self.state.commands.len())
            .filter(|i| !removed.contains(i))
            .collect();
        self.state.commands = mapping
            .iter()
            .map(|i| {
                let mut command = self.state.commands[*i].clone();
                command.after_ack = command
                    .after_ack
                    .iter()
                    .filter_map(|dependency| mapping.iter().position(|i| i == dependency))
                    .collect();
                command
            })
            .collect();
        self.destination_commands = mapping
            .iter()
            .map(|i| self.destination_commands[*i])
            .collect();
        self.command_price_sources = mapping
            .iter()
            .map(|i| self.command_price_sources[*i])
            .collect();
        self.normalize();
        Ok(())
    }
    /// A definite venue rejection resolves this intent and its unattempted
    /// descendants. It does not cancel a live order or erase pending fills.
    pub fn reject(&mut self, index: usize) -> Result<()> {
        let command = self
            .state
            .commands
            .get(index)
            .ok_or("rejected catalog command absent")?
            .clone();
        if !matches!(
            command.status,
            CommandStatus::Attempted | CommandStatus::Unknown
        ) {
            return Err("venue rejection without attempted request".into());
        }
        if let Some(slot) = catalog_order_slot(&self.state, command.action.order()) {
            match command.action {
                CatalogCommandAction::Post { .. } | CatalogCommandAction::Reduce { .. } => {
                    if !matches!(
                        self.state.sides[slot].1,
                        SideState::Order { filled_lots: 0, .. }
                    ) {
                        return Err("placement rejection contradicts a physical fill".into());
                    }
                    self.remove_order(slot)?;
                }
                CatalogCommandAction::Cancel { .. } | CatalogCommandAction::Amend { .. } => {
                    if let SideState::Order {
                        pending,
                        filled_lots,
                        total_lots,
                        ..
                    } = &mut self.state.sides[slot].1
                    {
                        if *filled_lots > *total_lots {
                            return Err(
                                "amend rejection contradicts physical amended execution".into()
                            );
                        }
                        *pending = OrderPending::Resting;
                    }
                }
            }
        }
        // Remove the request and dependency descendants without invoking the
        // unsent undo a second time on the just-restored physical order.
        self.state.commands[index].status = CommandStatus::Waiting;
        self.abandon(index)
    }
    pub fn confirm(&mut self, index: usize) -> Result<()> {
        let action = self.state.commands[index].action.clone();
        if let Some(slot) = catalog_order_slot(&self.state, action.order()) {
            match action {
                CatalogCommandAction::Cancel { .. } | CatalogCommandAction::Reduce { .. } => {
                    self.remove_order(slot)?
                }
                CatalogCommandAction::Post { .. } => {
                    if let SideState::Order { pending, .. } = &mut self.state.sides[slot].1 {
                        *pending = OrderPending::Resting;
                    }
                }
                CatalogCommandAction::Amend {
                    total_lots,
                    new_generation_offset,
                    ..
                } => {
                    self.order_price_sources[slot] = self.command_price_sources[index].clone();
                    if let SideState::Order {
                        total_lots: total,
                        filled_lots,
                        pending,
                        ..
                    } = &mut self.state.sides[slot].1
                    {
                        if *filled_lots >= total_lots {
                            return Err("amend confirmation retains completed order".into());
                        }
                        *total = total_lots;
                        *pending = OrderPending::Resting;
                    }
                    for (other, c) in self.state.commands.iter_mut().enumerate() {
                        if other != index && c.action.order() == action.order() {
                            match &mut c.action {
                                CatalogCommandAction::Cancel {
                                    generation_offset, ..
                                } => *generation_offset -= new_generation_offset,
                                CatalogCommandAction::Amend {
                                    generation_offset,
                                    new_generation_offset: next,
                                    ..
                                } => {
                                    *generation_offset -= new_generation_offset;
                                    *next -= new_generation_offset;
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        self.state.commands.remove(index);
        self.destination_commands.remove(index);
        self.command_price_sources.remove(index);
        for c in &mut self.state.commands {
            c.after_ack = c
                .after_ack
                .iter()
                .filter(|i| **i != index)
                .map(|i| if *i > index { i - 1 } else { *i })
                .collect();
        }
        self.normalize();
        Ok(())
    }
}
impl CatalogMode {
    /// Unresolved commands of this mode.
    pub fn commands(&self) -> usize {
        self.commands.len()
    }
}
type SlotKey = (i64, usize, i64, i64, crate::orders::Pending, bool);
/// Structural identity of an execution mode in venue atoms. Inactive slots
/// are represented by their unresolved commands, as in the wire signature.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct ExecutionModeKey {
    inventory_atoms: Option<i64>,
    slots: Vec<SlotKey>,
    commands: Vec<CatalogCommand>,
}

impl ExecutionModeKey {
    fn signature(&self) -> Result<String> {
        encode(self.inventory_atoms, &self.slots, &self.commands)
    }
}
/// The one encoding of an execution mode, shared by the engine state
/// ([`Execution::signature`]) and the catalog. Every unresolved command
/// carries the side it acts on (a post's side, the side of the order a
/// cancel or amend names; 0 when that order is unknown), so that the same
/// command on the bid and on the ask are two modes.
fn encode(
    inventory: Option<i64>,
    slots: &[SlotKey],
    commands: &[CatalogCommand],
) -> Result<String> {
    super::controller::fingerprint(&(inventory, slots, commands))
}
impl Catalog {
    pub fn structured(&self) -> bool {
        !self.structured_modes.is_empty()
    }
    fn canonical_slots(&self, sides: &[(i8, SideState)]) -> Vec<(i8, SideState)> {
        let mut canonical = sides.to_vec();
        for side in [-1, 1] {
            let mut states: Vec<_> = sides
                .iter()
                .filter(|(s, _)| *s == side)
                .map(|(_, state)| *state)
                .collect();
            states.sort_by_key(|state| !matches!(state, SideState::Order { .. }));
            let mut states = states.into_iter();
            for (_, state) in canonical.iter_mut().filter(|(s, _)| *s == side) {
                *state = states.next().expect("same side slot count");
            }
        }
        canonical
    }
    pub fn validate(&self) -> Result<()> {
        let mut lots = self.order_lots.clone();
        lots.sort_unstable();
        lots.dedup();
        if self.sides.is_empty()
            || self.sides.iter().any(|s| ![-1, 1].contains(s))
            || self.reference_maker_lot_range.is_some_and(|[min, max]| {
                min <= 0 || max < min
            })
            || lots.len() != self.order_lots.len()
            || self.order_lots.iter().any(|l| *l <= 0)
            || self.minimum_inventory_lots > self.maximum_inventory_lots
        {
            return Err("invalid execution mode catalog".into());
        }
        Ok(())
    }
    fn validate_commands(
        &self,
        sides: &[(i8, SideState)],
        commands: &[CatalogCommand],
    ) -> Result<()> {
        if sides
            .iter()
            .any(|(_, state)| matches!(state, SideState::Orphan(..)))
        {
            return Err("execution catalog requires independent exact command records".into());
        }
        let mut absent = std::collections::BTreeSet::new();
        for (index, command) in commands.iter().enumerate() {
            validate_dependencies(index, &command.after_ack)?;
            if ![-1, 1].contains(&command.action.side())
                || !matches!(
                    command.status,
                    CommandStatus::Waiting
                        | CommandStatus::Prepared
                        | CommandStatus::Attempted
                        | CommandStatus::Unknown
                )
                || !command.after_ack.is_empty() && command.status != CommandStatus::Waiting
            {
                return Err("invalid unresolved catalog command state".into());
            }
            match command.action.order() {
                CatalogOrderRef::Active { side, index } => {
                    if *side != command.action.side()
                        || sides
                            .iter()
                            .filter(|(s, state)| {
                                s == side && matches!(state, SideState::Order { .. })
                            })
                            .nth(*index)
                            .is_none()
                    {
                        return Err("catalog command target is not an active order".into());
                    }
                }
                CatalogOrderRef::Absent { index } => {
                    absent.insert(*index);
                }
            }
            match &command.action {
                CatalogCommandAction::Post { lots, .. }
                | CatalogCommandAction::Reduce { lots, .. }
                    if !self.order_lots.contains(lots) =>
                {
                    return Err("catalog command quantity outside support".into());
                }
                CatalogCommandAction::Amend {
                    total_lots,
                    generation_offset,
                    new_generation_offset,
                    ..
                } if !self.order_lots.contains(total_lots)
                    || new_generation_offset <= generation_offset =>
                {
                    return Err("invalid catalog amendment action".into());
                }
                _ => {}
            }
        }
        if absent.iter().copied().ne(0..absent.len()) {
            return Err("absent command order identities are not canonically ranked".into());
        }
        Ok(())
    }
    /// Signature of the execution state `sides` at `inventory_lots`.
    fn signature(
        &self,
        lot: i64,
        inventory_lots: i64,
        sides: &[(i8, SideState)],
        commands: &[CatalogCommand],
    ) -> Result<String> {
        self.execution_key(lot, inventory_lots, sides, commands)?
            .signature()
    }

    fn execution_key(
        &self,
        lot: i64,
        inventory_lots: i64,
        sides: &[(i8, SideState)],
        commands: &[CatalogCommand],
    ) -> Result<ExecutionModeKey> {
        self.validate_commands(sides, commands)?;
        let atoms = |lots: i64| lots.checked_mul(lot).ok_or("catalog quantity overflow");
        let mut slots = Vec::new();
        // Engine order: ask side (-1) before bid side (1).
        let mut ordered = sides.to_vec();
        ordered.sort_by_key(|(side, _)| *side);
        let mut ranks = std::collections::BTreeMap::<i8, usize>::new();
        for (side, state) in &ordered {
            if let SideState::Order {
                total_lots,
                filled_lots,
                pending: p,
                reduce_only,
            } = state
            {
                // Active orders are ranked by their relative order identity;
                // empty catalog positions do not create slots in that rank.
                let rank = ranks.entry(*side).or_default();
                let slot_rank = *rank;
                *rank += 1;
                let p = match p {
                    OrderPending::Resting => crate::orders::Pending::None,
                    OrderPending::Place(CommandStatus::Unknown)
                    | OrderPending::Reduce(CommandStatus::Unknown) => {
                        crate::orders::Pending::UnknownPlace
                    }
                    OrderPending::Place(_) | OrderPending::Reduce(_) => {
                        crate::orders::Pending::Place
                    }
                    OrderPending::Cancel(CommandStatus::Waiting) => crate::orders::Pending::None,
                    OrderPending::Cancel(CommandStatus::Unknown) => {
                        crate::orders::Pending::UnknownCancel
                    }
                    OrderPending::Cancel(_) => crate::orders::Pending::Cancel,
                    OrderPending::Amend {
                        status: CommandStatus::Waiting,
                        ..
                    } => crate::orders::Pending::None,
                    OrderPending::Amend {
                        status: CommandStatus::Unknown,
                        new_total_lots,
                    } => crate::orders::Pending::UnknownAmend {
                        new_total: atoms(*new_total_lots)?,
                    },
                    OrderPending::Amend { new_total_lots, .. } => crate::orders::Pending::Amend {
                        new_total: atoms(*new_total_lots)?,
                    },
                };
                slots.push((
                    i64::from(*side),
                    slot_rank,
                    atoms(*total_lots)?,
                    atoms(*filled_lots)?,
                    p,
                    *reduce_only,
                ));
            }
        }
        Ok(ExecutionModeKey {
            inventory_atoms: Some(atoms(inventory_lots)?),
            slots,
            commands: commands.to_vec(),
        })
    }
    fn name(
        inventory_lots: i64,
        sides: &[(i8, SideState)],
        commands: &[CatalogCommand],
    ) -> Result<String> {
        let mut name = format!("inv{inventory_lots}");
        let mut counts = std::collections::BTreeMap::<i8, usize>::new();
        for (side, _) in sides {
            *counts.entry(*side).or_default() += 1;
        }
        let mut ranks = std::collections::BTreeMap::<i8, usize>::new();
        for (side, state) in sides {
            let tag = if *side == 1 { "bid" } else { "ask" };
            let rank = ranks.entry(*side).or_default();
            if counts.get(side).copied().unwrap_or_default() > 1 {
                name.push_str(&format!("|{tag}[{rank}]:{}", state.name()));
            } else {
                name.push_str(&format!("|{tag}:{}", state.name()));
            }
            *rank += 1;
        }
        if !commands.is_empty() {
            name.push_str("|commands=");
            name.push_str(&super::controller::fingerprint(&commands)?);
        }
        Ok(name)
    }
    /// The catalog mode (index into `modes`, as `Catalog::modes(lot)`
    /// returns them) the engine is in at `inventory_lots` with slot states
    /// `sides` in any slot order: the mode of the same engine signature.
    /// None: outside the catalog.
    pub fn find(
        &self,
        lot: i64,
        modes: &[CatalogMode],
        inventory_lots: i64,
        sides: &[(i8, SideState)],
        commands: &[CatalogCommand],
    ) -> Result<Option<usize>> {
        if sides.len() != self.sides.len() {
            return Err("catalog slot count mismatch".into());
        }
        let sides = self.canonical_slots(sides);
        let signature = self.signature(lot, inventory_lots, &sides, commands)?;
        Ok(modes.iter().position(|mode| mode.signature == signature))
    }
    /// Every mode of the catalog, in its canonical order (inventory, then
    /// side states in catalog order). Two states with the same signature
    /// (an orphan command on either side) are one mode, the first kept.
    /// `modes(lot)`, derived once per catalog instance: the released catalog
    /// is immutable and its modes were rebuilt for every event. The memo is
    /// keyed by the lot and the catalog's shape, so a catalog still being
    /// assembled is derived afresh.
    pub fn modes_shared(&self, lot: i64) -> Result<std::sync::Arc<[CatalogMode]>> {
        self.derived_catalog(lot).map(|catalog| catalog.modes.clone())
    }

    fn derived_catalog(&self, lot: i64) -> Result<std::sync::Arc<DerivedCatalog>> {
        let shape = [
            self.sides.len(),
            self.order_lots.len(),
            self.structured_modes.len(),
        ];
        if let Some(cached) = self.derived.0.get()
            && cached.lot == lot
            && cached.shape == shape
        {
            return Ok(cached.clone());
        }
        let (modes, by_state) = self.indexed_modes(lot)?;
        let catalog = std::sync::Arc::new(DerivedCatalog {
            lot,
            shape,
            modes: modes.into(),
            by_state,
        });
        let _ = self.derived.0.set(catalog.clone());
        Ok(catalog)
    }

    fn state_mode(&self, lot: i64, key: &ExecutionModeKey) -> Result<Option<(usize, String)>> {
        let catalog = self.derived_catalog(lot)?;
        Ok(catalog
            .by_state
            .get(key)
            .map(|&index| (index, catalog.modes[index].name.clone())))
    }

    /// Integer candidate seeds for a reference lot domain. The endpoints
    /// are inclusive. Midpoints split the widest remaining hole first, so
    /// producing k candidates never requires enumerating the domain width.
    pub fn maker_lot_seeds([minimum, maximum]: [i64; 2], budget: usize) -> Result<Vec<i64>> {
        if minimum <= 0 || maximum < minimum || budget < 2 {
            return Err("invalid bounded Maker lot domain".into());
        }
        let mut selected = std::collections::BTreeSet::from([minimum, maximum]);
        let mut holes = std::collections::BinaryHeap::from([(maximum - minimum, minimum, maximum)]);
        while selected.len() < budget {
            let Some((span, lo, hi)) = holes.pop() else { break };
            if span <= 1 { break; }
            let mid = lo + span / 2;
            selected.insert(mid);
            holes.push((mid - lo, lo, mid));
            holes.push((hi - mid, mid, hi));
        }
        Ok(selected.into_iter().collect())
    }

    pub fn modes(&self, lot: i64) -> Result<Vec<CatalogMode>> {
        self.indexed_modes(lot).map(|(modes, _)| modes)
    }

    fn indexed_modes(
        &self,
        lot: i64,
    ) -> Result<(Vec<CatalogMode>, ExecutionModeIndex)> {
        self.validate()?;
        if lot <= 0 {
            return Err("invalid catalog lot".into());
        }
        if self.structured_modes.is_empty() {
            return Err("execution catalog requires explicit reachable structured_modes".into());
        }
        let mut modes = Vec::with_capacity(self.structured_modes.len());
        let mut keys = std::collections::HashMap::with_capacity(self.structured_modes.len());
        for declared in &self.structured_modes {
            let key = self.mode_key(lot, declared)?;
            let mode = self.describe_mode(declared, &key)?;
            if keys.insert(key, modes.len()).is_some() {
                return Err("duplicate structured execution catalog mode".into());
            }
            modes.push(mode);
        }
        Ok((modes, keys))
    }

    /// Derive a single reached successor without rebuilding the catalog.
    /// The caller validates the fixed catalog metadata before expanding it.
    pub fn derive_mode(&self, lot: i64, declared: &CatalogState) -> Result<CatalogMode> {
        let key = self.mode_key(lot, declared)?;
        self.describe_mode(declared, &key)
    }

    pub(super) fn mode_key(&self, lot: i64, declared: &CatalogState) -> Result<ExecutionModeKey> {
        if lot <= 0 {
            return Err("invalid catalog lot".into());
        }
        if declared.inventory_lots < self.minimum_inventory_lots
            || declared.inventory_lots > self.maximum_inventory_lots
            || declared.sides.len() != self.sides.len()
            || declared
                .sides
                .iter()
                .zip(&self.sides)
                .any(|((side, state), expected)| {
                    side != expected
                        || matches!(
                            state,
                            SideState::Order {
                                total_lots,
                                filled_lots,
                                pending:
                                    OrderPending::Amend {
                                        new_total_lots,
                                        ..
                                    },
                                ..
                            } if !self.order_lots.contains(total_lots)
                                || *filled_lots < 0
                                || *filled_lots >= (*total_lots).max(*new_total_lots)
                                || !self.order_lots.contains(new_total_lots)
                        )
                        || matches!(
                            state,
                            SideState::Order {
                                total_lots,
                                filled_lots,
                                pending,
                                ..
                            } if !matches!(pending, OrderPending::Amend { .. }) && (!self.order_lots.contains(total_lots)
                                || *filled_lots < 0
                                || *filled_lots >= *total_lots)
                        )
                })
        {
            return Err("invalid structured execution catalog mode".into());
        }
        // The projection visits active slots in relative rank order. Moving
        // inactive slots to the end cannot change the key.
        self.execution_key(
            lot,
            declared.inventory_lots,
            &declared.sides,
            &declared.commands,
        )
    }

    pub(super) fn describe_mode(
        &self,
        declared: &CatalogState,
        key: &ExecutionModeKey,
    ) -> Result<CatalogMode> {
        let sides = self.canonical_slots(&declared.sides);
        Ok(CatalogMode {
            name: Self::name(declared.inventory_lots, &sides, &declared.commands)?,
            signature: key.signature()?,
            inventory_lots: declared.inventory_lots,
            sides,
            commands: declared.commands.clone(),
        })
    }
    /// The mode right after `commands` of a template are prepared in
    /// `mode`, or why the template is outside the catalog.
    pub fn after(&self, mode: &CatalogMode, commands: &[TemplateCommand]) -> Result<CatalogState> {
        self.validate_commands(&mode.sides, &mode.commands)?;
        let mut sides = mode.sides.clone();
        let mut pending = mode.commands.clone();
        let mut next_absent = pending
            .iter()
            .filter_map(|command| match command.action.order() {
                CatalogOrderRef::Absent { index } => Some(index + 1),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        for (index, command) in commands.iter().enumerate() {
            validate_dependencies(index, &command.after_ack)?;
            let waiting = !command.after_ack.is_empty();
            let status = if waiting {
                CommandStatus::Waiting
            } else {
                CommandStatus::Prepared
            };
            let target = |slot: &Slot| -> Result<CatalogOrderRef> {
                if sides
                    .iter()
                    .filter(|(side, state)| {
                        *side == slot.side && matches!(state, SideState::Order { .. })
                    })
                    .nth(slot.index)
                    .is_none()
                {
                    return Err("template command target absent in source state".into());
                }
                Ok(CatalogOrderRef::Active {
                    side: slot.side,
                    index: slot.index,
                })
            };
            let catalog_action = match &command.action {
                TemplateAction::Post { side, lots, .. }
                | TemplateAction::Reduce { side, lots, .. } => {
                    let order = if waiting {
                        let order = CatalogOrderRef::Absent { index: next_absent };
                        next_absent += 1;
                        order
                    } else {
                        CatalogOrderRef::Active {
                            side: *side,
                            index: sides
                                .iter()
                                .filter(|(s, state)| {
                                    s == side && matches!(state, SideState::Order { .. })
                                })
                                .count(),
                        }
                    };
                    if !self.order_lots.contains(lots) {
                        return Err("template quantity outside catalog".into());
                    }
                    match &command.action {
                        TemplateAction::Post { .. } => CatalogCommandAction::Post {
                            order,
                            side: *side,
                            lots: *lots,
                        },
                        _ => CatalogCommandAction::Reduce {
                            order,
                            side: *side,
                            lots: *lots,
                            limit: true,
                        },
                    }
                }
                TemplateAction::Cancel { slot } => CatalogCommandAction::Cancel {
                    order: target(slot)?,
                    side: slot.side,
                    generation_offset: 0,
                },
                TemplateAction::Amend {
                    slot, total_lots, ..
                } => CatalogCommandAction::Amend {
                    order: target(slot)?,
                    side: slot.side,
                    generation_offset: 0,
                    new_generation_offset: 1,
                    total_lots: *total_lots,
                },
            };
            pending.push(CatalogCommand {
                action: catalog_action,
                status,
                after_ack: command
                    .after_ack
                    .iter()
                    .map(|i| mode.commands.len() + i)
                    .collect(),
            });
            // Preparing a dependent command creates only a Waiting intent.
            // No order, quantity reservation or order pending flag is invented.
            if waiting {
                continue;
            }
            match &command.action {
                TemplateAction::Post { side, lots, .. } => {
                    if !self.order_lots.contains(lots) {
                        return Err("post template lots outside the execution catalog".into());
                    }
                    // The sum of every remaining own order on this side can
                    // fill before another decision. Bound that full prefix,
                    // rather than validating each order in isolation.
                    let remaining = sides.iter().filter(|(s, _)| s == side).try_fold(
                        *lots,
                        |sum, (_, state)| match state {
                            SideState::Order { .. } => sum
                                .checked_add(state.remaining_bound())
                                .ok_or_else(|| "catalog outstanding quantity overflow".to_string()),
                            _ => Ok(sum),
                        },
                    )?;
                    let reach = mode
                        .inventory_lots
                        .checked_add(i64::from(*side) * remaining)
                        .ok_or("catalog inventory overflow")?;
                    if (*side > 0 && reach > self.maximum_inventory_lots)
                        || (*side < 0 && reach < self.minimum_inventory_lots)
                    {
                        return Err(
                            "combined same-side orders could fill beyond the execution catalog inventory"
                                .into(),
                        );
                    }
                    let state = sides
                        .iter_mut()
                        .filter(|(s, _)| s == side)
                        .map(|(_, s)| s)
                        .find(|s| **s == SideState::Empty)
                        .ok_or("post template has no empty slot on its side")?;
                    *state = SideState::Order {
                        total_lots: *lots,
                        filled_lots: 0,
                        pending: OrderPending::Place(CommandStatus::Prepared),
                        reduce_only: false,
                    };
                }
                TemplateAction::Cancel { slot } => {
                    let mut rank = 0usize;
                    let state = sides
                        .iter_mut()
                        .filter(|(s, _)| *s == slot.side)
                        .find_map(|(_, state)| {
                            if matches!(state, SideState::Order { .. }) {
                                let selected = rank == slot.index;
                                rank += 1;
                                selected.then_some(state)
                            } else {
                                None
                            }
                        })
                        .ok_or("cancel template side outside the execution catalog")?;
                    match state {
                        SideState::Order {
                            total_lots,
                            filled_lots,
                            pending: OrderPending::Resting,
                            reduce_only,
                        } => {
                            *state = SideState::Order {
                                total_lots: *total_lots,
                                filled_lots: *filled_lots,
                                pending: OrderPending::Cancel(CommandStatus::Prepared),
                                reduce_only: *reduce_only,
                            };
                        }
                        _ => {
                            return Err(
                                "cancel template in a mode without a resting order on its slot"
                                    .into(),
                            );
                        }
                    }
                }
                TemplateAction::Amend {
                    slot, total_lots, ..
                } => {
                    if !self.order_lots.contains(total_lots) {
                        return Err("amend total outside the execution catalog".into());
                    }
                    let target = sides
                        .iter()
                        .enumerate()
                        .filter(|(_, (side, state))| {
                            *side == slot.side && matches!(state, SideState::Order { .. })
                        })
                        .nth(slot.index)
                        .map(|(index, _)| index)
                        .ok_or("amend template side outside the execution catalog")?;
                    let (old_total, filled, reduce_only) = match sides[target].1 {
                        SideState::Order {
                            total_lots,
                            filled_lots,
                            pending: OrderPending::Resting,
                            reduce_only,
                        } if total_lots > filled_lots && total_lots >= 0 => {
                            (total_lots, filled_lots, reduce_only)
                        }
                        _ => {
                            return Err(
                                "amend template in a mode without a resting order on its slot"
                                    .into(),
                            );
                        }
                    };
                    if *total_lots <= filled {
                        return Err("amend total does not exceed confirmed fills".into());
                    }
                    let remaining = sides
                        .iter()
                        .enumerate()
                        .filter(|(_, (side, _))| *side == slot.side)
                        .try_fold(
                            (*total_lots).max(old_total) - filled,
                            |sum, (index, (_, other))| match other {
                                SideState::Order { .. } if index != target => {
                                    sum.checked_add(other.remaining_bound()).ok_or_else(|| {
                                        "catalog outstanding quantity overflow".to_string()
                                    })
                                }
                                _ => Ok(sum),
                            },
                        )?;
                    let reach = mode
                        .inventory_lots
                        .checked_add(i64::from(slot.side) * remaining)
                        .ok_or("catalog inventory overflow")?;
                    if (slot.side > 0 && reach > self.maximum_inventory_lots)
                        || (slot.side < 0 && reach < self.minimum_inventory_lots)
                    {
                        return Err("amended same-side orders could fill beyond the execution catalog inventory".into());
                    }
                    if reduce_only
                        && (i64::from(slot.side) * mode.inventory_lots >= 0
                            || remaining > mode.inventory_lots.abs()
                            || sides.iter().any(|(side, state)| {
                                *side == -slot.side && matches!(state, SideState::Order { .. })
                            }))
                    {
                        return Err(
                            "amended reduce-only order can exceed confirmed inventory".into()
                        );
                    }
                    sides[target].1 = SideState::Order {
                        total_lots: old_total,
                        filled_lots: filled,
                        pending: OrderPending::Amend {
                            status: CommandStatus::Prepared,
                            new_total_lots: *total_lots,
                        },
                        reduce_only,
                    };
                }
                TemplateAction::Reduce { side, lots, .. } => {
                    if !self.order_lots.contains(lots)
                        || i64::from(*side) * mode.inventory_lots >= 0
                        || sides.iter().any(|(other, state)| {
                            *other == -*side && matches!(state, SideState::Order { .. })
                        })
                    {
                        return Err("reduce template is outside confirmed inventory support".into());
                    }
                    let remaining = sides.iter().filter(|(s, _)| s == side).try_fold(
                        *lots,
                        |sum, (_, state)| match state {
                            SideState::Order { .. } => sum
                                .checked_add(state.remaining_bound())
                                .ok_or_else(|| "catalog outstanding quantity overflow".to_string()),
                            _ => Ok(sum),
                        },
                    )?;
                    if remaining > mode.inventory_lots.abs() {
                        return Err("reduce template can cross confirmed inventory".into());
                    }
                    let state = sides
                        .iter_mut()
                        .filter(|(s, _)| s == side)
                        .map(|(_, state)| state)
                        .find(|state| **state == SideState::Empty)
                        .ok_or("reduce template has no empty slot on its side")?;
                    *state = SideState::Order {
                        total_lots: *lots,
                        filled_lots: 0,
                        pending: OrderPending::Reduce(CommandStatus::Prepared),
                        reduce_only: true,
                    };
                }
            }
        }
        self.validate_commands(&sides, &pending)?;
        Ok(CatalogState {
            inventory_lots: mode.inventory_lots,
            sides,
            commands: pending,
        })
    }
}
/// A received authoritative terminal report removes the quote from the
/// observable catalog even while canonical accounting waits for its fills.
fn known_terminal(state: &State, id: u64, order: &crate::engine::ManagedOrder) -> bool {
    state
        .terminal_reports
        .get(&id)
        .is_some_and(|report| report.order.id == id && report.order.generation == order.generation)
}

/// The currently visible Core orders in stable generation order within each side.
pub(super) struct ActiveOrders<'a> {
    sides: [Vec<(u64, &'a crate::engine::ManagedOrder)>; 2],
}

impl<'a> ActiveOrders<'a> {
    pub(super) fn from_state(state: &'a State) -> Result<Self> {
        let mut orders = Self { sides: [Vec::new(), Vec::new()] };
        for (&id, order) in &state.orders {
            if order.order.terminal || known_terminal(state, id, order) {
                continue;
            }
            let index = match order.order.side {
                -1 => 0,
                1 => 1,
                _ => return Err("invalid active order side".into()),
            };
            orders.sides[index].push((id, order));
        }
        Ok(orders)
    }

    pub(super) fn order(&self, side: i8, rank: usize) -> Option<(u64, &'a crate::engine::ManagedOrder)> {
        match side {
            -1 => self.sides[0].get(rank).copied(),
            1 => self.sides[1].get(rank).copied(),
            _ => None,
        }
    }
}

/// Immutable Core intents in creation order with their unresolved dependencies.
fn unresolved_intents(state: &State) -> Result<Vec<(&crate::engine::Intent, Vec<usize>)>> {
    let mut pending = Vec::new();
    let mut indices = std::collections::BTreeMap::new();
    for (&id, intent) in &state.commands {
        match intent.status {
            CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned => continue,
            CommandStatus::Waiting | CommandStatus::Prepared | CommandStatus::Attempted
                | CommandStatus::Unknown if id == intent.command.id => {}
            _ => return Err("unresolved execution command outside supported phases".into()),
        }
        let mut dependencies = Vec::new();
        for predecessor in &intent.command.after_ack {
            let prior = state.commands.get(predecessor).ok_or("command dependency absent")?;
            if prior.status != CommandStatus::Confirmed {
                dependencies.push(*indices.get(predecessor).ok_or("dependency is failed or out of order")?);
            }
        }
        dependencies.sort_unstable();
        validate_dependencies(pending.len(), &dependencies)?;
        if !dependencies.is_empty() && intent.status != CommandStatus::Waiting {
            return Err("active command has an unconfirmed dependency".into());
        }
        indices.insert(id, pending.len());
        pending.push((intent, dependencies));
    }
    Ok(pending)
}

impl Slot {
    pub fn order<'a>(&self, state: &'a State) -> Result<(u64, &'a crate::engine::ManagedOrder)> {
        if ![-1, 1].contains(&self.side) {
            return Err("invalid logical slot side".into());
        }
        state
            .orders
            .iter()
            .filter(|(id, o)| {
                !o.order.terminal
                    && !known_terminal(state, **id, o)
                    && o.order.side == i64::from(self.side)
            })
            .nth(self.index)
            .map(|(id, o)| (*id, o))
            .ok_or_else(|| "active logical order slot absent".into())
    }
}
/// A Reduce proof covers every competing physical IOC outcome, including
/// zero execution, rather than demanding an invented full-fill witness.
fn validate_reduce_execution(
    program: &Program,
    mode: usize,
    command: &TemplateCommand,
    side: i8,
    lots: i64,
    price: &Price,
) -> Result<()> {
    let joint = program
        .joint
        .as_ref()
        .ok_or("IOC proof requires joint physical law")?;
    let current = joint
        .law
        .catalog
        .get(mode)
        .ok_or("IOC source catalog absent")?;
    if current
        .sides
        .iter()
        .any(|(_, state)| *state != SideState::Empty)
        || i128::from(current.inventory_lots) * i128::from(side) >= 0
        || i128::from(lots) > i128::from(current.inventory_lots).abs()
    {
        return Err("IOC template outside empty-order branchwise reduction support".into());
    }
    let units = program
        .contract
        .as_ref()
        .ok_or("IOC proof requires contract units")?
        .units();
    let mut expected = std::collections::BTreeSet::new();
    let mut outcomes = 0usize;
    for event in &joint.law.events {
        let Some(completion) = &event.completion else {
            continue;
        };
        let source = joint
            .law
            .catalog
            .get(event.mode)
            .ok_or("IOC physical source absent")?;
        if source.inventory_lots != current.inventory_lots {
            continue;
        }
        let Some((event_side, state)) = source.sides.get(completion.source_slot) else {
            return Err("IOC completion slot absent".into());
        };
        if *event_side != side
            || !matches!(state, SideState::Order { total_lots, filled_lots: 0,
            pending: OrderPending::Reduce(CommandStatus::Attempted), reduce_only: true, .. } if *total_lots == lots)
        {
            continue;
        }
        if source
            .sides
            .iter()
            .enumerate()
            .any(|(slot, (_, state))| slot != completion.source_slot && *state != SideState::Empty)
        {
            continue;
        }
        outcomes += 1;
        let attachment = program
            .edge_wealth
            .iter()
            .find(|a| a.mode == event.mode && a.flow == event.flow && a.label == event.label);
        if event.fill_legs.is_empty() {
            if attachment.is_some() {
                return Err("zero-execution IOC cannot book a fill reward".into());
            }
            continue;
        }
        if event.fill_legs.len() != 1 {
            return Err("IOC scope requires one aggregate physical execution leg".into());
        }
        let leg = &event.fill_legs[0];
        if leg.slot != completion.source_slot
            || leg.quantity_atoms <= 0
            || leg.quantity_atoms % units.lot != 0
            || leg.quantity_atoms / units.lot > lots
            || leg.price_offset_atoms % units.tick != 0
        {
            return Err("IOC physical leg contradicts submitted quantity or tick units".into());
        }
        let improvement = leg
            .price_offset_atoms
            .checked_div(units.tick)
            .and_then(|n| n.checked_mul(-i64::from(side)))
            .ok_or("IOC price proof overflow")?;
        if improvement < 0 {
            return Err("IOC execution worsens its limit price".into());
        }
        let attachment = attachment.ok_or("IOC physical fill lacks its taker wealth attachment")?;
        if attachment.paths.is_empty() {
            return Err("IOC fill has no hidden-state wealth paths".into());
        }
        for (index, path) in attachment.paths.iter().enumerate() {
            if path.fills.len() != 1 {
                return Err("IOC wealth path must match its one physical leg".into());
            }
            let fill = &path.fills[0];
            if fill.liquidity != super::wealth::Liquidity::Taker
                || fill.side != side
                || fill.lots != leg.quantity_atoms / units.lot
                || fill.edge_axis != price.axis
                || fill.edge_offset_ticks != improvement
            {
                return Err("IOC template, execution price and taker wealth disagree".into());
            }
            expected.insert((
                event.mode,
                event.flow.clone(),
                event.label.clone(),
                index,
                0usize,
            ));
        }
    }
    let actual: std::collections::BTreeSet<_> = command
        .wealth_links
        .iter()
        .map(|link| {
            (
                link.mode,
                link.flow.clone(),
                link.label.clone(),
                link.path,
                link.fill,
            )
        })
        .collect();
    if outcomes == 0 || expected != actual || actual.len() != command.wealth_links.len() {
        return Err("IOC proof must cover every supported physical fill exactly once".into());
    }
    Ok(())
}
/// Joint prices are frozen per command. Verify the template reset and the
/// physical fill's self-financing attachment against the same declared field.
fn validate_joint_prices(program: &Program) -> Result<()> {
    let Some(runtime) = program.joint.as_ref() else {
        return Ok(());
    };
    let law = &runtime.law;
    let units = program
        .contract
        .as_ref()
        .ok_or("joint price proof contract absent")?
        .units();
    if let Some(fifo) = &law.fifo {
        let contract = program.contract.as_ref().ok_or("FIFO contract absent")?;
        // An account schedule binds the rate exactly. Without one the rate
        // is a declared Shadow assumption, marked as such, within the
        // contract's fee range.
        if fifo.maker_fee_declared != contract.fee_schedule.is_none() {
            return Err("FIFO maker fee provenance differs from the contract".into());
        }
        let fee = program.valuation_fees()?.maker_fee_millibp as f64
            / crate::contracts::FEE_RATE_DENOMINATOR as f64;
        let value = contract.notional(units.tick, units.lot)? as f64
            / 10_f64.powi(i32::from(contract.money_decimals));
        if fifo.tick_atoms.is_some_and(|tick| tick <= 0 || tick != units.tick)
            || fifo.maker_fee_rate != fee || fifo.wealth.tick_lot_value != value
            || runtime.mark_wealth.as_ref().is_none_or(|mark|
                mark.mark_axis != fifo.wealth.mark_axis || mark.tick_lot_value != value)
        {
            return Err("FIFO settlement differs from public Mark or contract fee schedule".into());
        }
    }
    for event in &law.events {
        if event.fill_legs.is_empty() {
            continue;
        }
        let attachment = program
            .joint_wealth
            .iter()
            .find(|a| a.mode == event.mode && a.flow == event.flow && a.label == event.label)
            .ok_or("physical fill lacks exact self-financing wealth")?;
        if attachment.paths.is_empty() {
            return Err("physical fill wealth has no supported paths".into());
        }
        for path in &attachment.paths {
            if path.fills.len() != event.fill_legs.len() {
                return Err("physical fill/wealth leg count mismatch".into());
            }
            for (fill, leg) in path.fills.iter().zip(&event.fill_legs) {
                let field = if let Some(command) = leg.command {
                    law.command_price_fields
                        .get(event.mode)
                        .and_then(|row| row.get(command))
                        .and_then(Option::as_ref)
                } else {
                    law.order_price_fields
                        .get(event.mode)
                        .and_then(|row| row.get(leg.slot))
                }
                .ok_or("physical fill has no frozen price field")?;
                let side = law
                    .catalog
                    .get(event.mode)
                    .and_then(|m| m.sides.get(leg.slot))
                    .map(|s| s.0)
                    .ok_or("physical fill side absent")?;
                let axis = fill
                    .price_axis
                    .ok_or("physical fill wealth price axis absent")?;
                if leg.quantity_atoms % units.lot != 0
                    || leg.price_offset_atoms % units.tick != 0
                    || fill.side != side
                    || fill.lots != leg.quantity_atoms / units.lot
                    || fill.price_ticks != leg.price_offset_atoms as f64 / units.tick as f64
                    || field.intercept != 0.0
                    || !field.nonlinear.is_empty()
                    || field
                        .coefficients
                        .iter()
                        .enumerate()
                        .any(|(i, v)| *v != if i == axis { 1.0 } else { 0.0 })
                {
                    return Err(
                        "physical fill, command generation price and wealth disagree".into(),
                    );
                }
            }
        }
    }
    Ok(())
}
fn validate_joint_command_price(
    program: &Program,
    template: &Template,
    index: usize,
    price: &Price,
) -> Result<()> {
    let runtime = program
        .joint
        .as_ref()
        .ok_or("joint command price law absent")?;
    let law = &runtime.law;
    let binding = law
        .interventions
        .iter()
        .find(|b| b.mode == template.mode && b.action == template.action_id)
        .ok_or("joint template command transport absent")?;
    let action = program
        .modes
        .get(template.mode)
        .and_then(|m| m.interventions.iter().find(|a| a.id == template.action_id))
        .ok_or("joint template reset absent")?;
    let new_commands: Vec<_> = binding
        .destination_commands
        .iter()
        .enumerate()
        .filter_map(|(i, from)| from.is_none().then_some(i))
        .collect();
    if new_commands.len() != template.commands.len() {
        return Err("joint template/new command count mismatch".into());
    }
    let command = *new_commands
        .get(index)
        .ok_or("joint template new command absent")?;
    let field = law
        .command_price_fields
        .get(action.reset.mode)
        .and_then(|row| row.get(command))
        .and_then(Option::as_ref)
        .ok_or("new priced command lacks frozen field")?;
    let axes: Vec<_> = field
        .coefficients
        .iter()
        .enumerate()
        .filter(|(_, v)| **v != 0.0)
        .collect();
    if field.intercept != 0.0 || !field.nonlinear.is_empty() || axes.len() != 1 || *axes[0].1 != 1.0
    {
        return Err("new command price is not one immutable coordinate".into());
    }
    let axis = axes[0].0;
    let row = action.reset.couplings.get(axis);
    if action.reset.shift.get(axis) != Some(&(price.offset_ticks as f64))
        || action.reset.scale.get(axis) != Some(&0.0)
        || row.is_none_or(|row| {
            row.iter()
                .enumerate()
                .any(|(i, v)| *v != if i == price.axis { 1.0 } else { 0.0 })
        })
    {
        return Err("template reset does not freeze the exact submitted price".into());
    }
    Ok(())
}

impl Execution {
    pub fn validate(&self, program: &Program) -> Result<()> {
        validate_joint_prices(program)?;
        if self.maximum_slots == 0 || self.maximum_commands == 0 || self.templates.is_empty() {
            return Err("missing finite execution template domain".into());
        }
        let templates = self.template_index();
        if let Some(joint) = program.joint.as_ref() {
            let offset = program
                .hidden_states
                .checked_sub(1)
                .ok_or("joint theta domain empty")?;
            let price_axes: std::collections::BTreeSet<_> = program
                .binding
                .features
                .iter()
                .enumerate()
                .filter_map(|(index, feature)| {
                    matches!(
                        feature,
                        Feature::SlotPrice { .. } | Feature::CommandPrice { .. }
                    )
                    .then_some(offset + index)
                })
                .collect();
            // The request headroom resource (#187): a command impulse
            // consumes exactly one unit per command of its exact bundle.
            let request_axis = program
                .binding
                .features
                .iter()
                .position(|f| matches!(f, Feature::RemainingRequests))
                .map(|index| offset + index);
            if joint.law.request_headroom_axis != request_axis {
                return Err(
                    "joint request headroom axis differs from the Core feature binding".into(),
                );
            }
            if joint.law.catalog.len() != program.modes.len() {
                return Err("joint catalog/model mode count mismatch".into());
            }
            for (index, mode) in program.modes.iter().enumerate() {
                let commands = joint.law.catalog[index].commands.len();
                let rank = self
                    .maximum_commands
                    .checked_sub(commands)
                    .ok_or("joint command capacity exceeded")? as u64;
                if mode.resource_rank != rank {
                    return Err("joint resource rank must equal remaining command capacity".into());
                }
                for action in &mode.interventions {
                    if action.wealth.intercept != 0.0
                        || action.wealth.coefficients.iter().any(|v| *v != 0.0)
                        || !action.wealth.nonlinear.is_empty()
                    {
                        return Err("command intervention cannot create an economic reward".into());
                    }
                    if action.reset.scale.len() != program.dimension
                        || action.reset.shift.len() != program.dimension
                    {
                        return Err("command intervention reset dimension mismatch".into());
                    }
                    for axis in 0..program.dimension {
                        if !price_axes.contains(&axis)
                            && Some(axis) != request_axis
                            && (action.reset.scale[axis] != 1.0
                                || action.reset.shift[axis] != 0.0
                                || action
                                    .reset
                                    .couplings
                                    .get(axis)
                                    .is_some_and(|row| row.iter().any(|v| *v != 0.0)))
                        {
                            return Err(
                                "joint command impulse may change only fixed execution prices"
                                    .into(),
                            );
                        }
                    }
                    let destination = joint
                        .law
                        .catalog
                        .get(action.reset.mode)
                        .ok_or("joint intervention destination absent")?;
                    if destination.inventory_lots != joint.law.catalog[index].inventory_lots {
                        return Err("local command impulse cannot change physical inventory".into());
                    }
                    let template = templates
                        .get(&(index, action.id.as_str()))
                        .ok_or("joint command impulse lacks exact template")?;
                    if let Some(axis) = request_axis
                        && (action.reset.scale[axis] != 1.0
                            || action.reset.shift[axis] != -(template.commands.len() as f64)
                            || action
                                .reset
                                .couplings
                                .get(axis)
                                .is_some_and(|row| row.iter().any(|v| *v != 0.0)))
                    {
                        return Err(
                            "joint command impulse must consume one request unit per command"
                                .into(),
                        );
                    }
                    if commands.checked_add(template.commands.len())
                        != Some(destination.commands.len())
                    {
                        return Err(
                            "command impulse resource consumption differs from its exact bundle"
                                .into(),
                        );
                    }
                }
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for template in &self.templates {
            template.validate_dependencies()?;
            if !seen.insert((template.mode, &template.action_id))
                || template.commands.is_empty()
                || template.commands.len() > self.maximum_commands
            {
                return Err("duplicate or unbounded action template".into());
            }
            let mode = program
                .modes
                .get(template.mode)
                .ok_or("template mode missing")?;
            let is_flow = mode.flows.iter().any(|f| f.id == template.action_id);
            let is_intervention = mode
                .interventions
                .iter()
                .any(|intervention| intervention.id == template.action_id);
            if !is_flow && !is_intervention {
                return Err("template action absent from joint model".into());
            }
            if is_flow {
                return Err("flow action cannot carry an execution template".into());
            }
            for (command_index, command) in template.commands.iter().enumerate() {
                let economic = match &command.action {
                    TemplateAction::Post { side, price, lots }
                    | TemplateAction::Reduce { side, price, lots } => Some((*side, price, *lots)),
                    TemplateAction::Amend {
                        slot,
                        price,
                        total_lots,
                    } => {
                        if slot.index >= self.maximum_slots {
                            return Err("invalid template amend slot".into());
                        }
                        Some((slot.side, price, *total_lots))
                    }
                    TemplateAction::Cancel { slot } => {
                        if slot.index >= self.maximum_slots || ![-1, 1].contains(&slot.side) {
                            return Err("invalid template cancel slot".into());
                        }
                        None
                    }
                };
                if let Some((side, price, lots)) = economic {
                    let reduce = matches!(command.action, TemplateAction::Reduce { .. });
                    let direct_joint = program.joint.is_some();
                    if ![-1, 1].contains(&side)
                        || lots <= 0
                        || !direct_joint && !reduce && command.wealth_links.is_empty()
                    {
                        return Err("template lacks self-financing execution price proof".into());
                    }
                    let feature = price
                        .axis
                        .checked_sub(program.hidden_states - 1)
                        .and_then(|i| program.binding.features.get(i));
                    let edge =
                        matches!(feature, Some(Feature::QuoteEdge { side: s, .. }) if *s == side);
                    if !edge
                        && !matches!(
                            feature,
                            Some(Feature::BestBid | Feature::BestAsk | Feature::SlotPrice { .. })
                        )
                    {
                        return Err(
                            "template price must use an authoritative integer tick coordinate"
                                .into(),
                        );
                    }
                    if direct_joint {
                        if !matches!(
                            feature,
                            Some(Feature::BestBid | Feature::BestAsk | Feature::SlotPrice { .. })
                        ) {
                            return Err(
                                "joint command price requires an absolute tick source".into()
                            );
                        }
                        validate_joint_command_price(program, template, command_index, price)?;
                        continue;
                    }
                    if reduce && !edge {
                        return Err(
                            "IOC templates require the same physical quote-edge wealth law".into(),
                        );
                    }
                    if edge {
                        // The posted order's edge is the side's edge less the
                        // offset: the intervention resets the coordinate by
                        // exactly that, and every fill it links books the
                        // order's own edge.
                        let reset = &mode
                            .interventions
                            .iter()
                            .find(|i| i.id == template.action_id)
                            .ok_or("edge template must be an intervention")?
                            .reset;
                        let expected = -(f64::from(side) * price.offset_ticks as f64);
                        let row = reset.couplings.get(price.axis);
                        let coupled = row.is_some_and(|row| row.iter().any(|v| *v != 0.0));
                        let valid = reset.scale.get(price.axis) == Some(&1.0)
                            && reset.shift.get(price.axis) == Some(&expected)
                            && !coupled;
                        if !valid {
                            return Err(
                                "edge template's reset does not move the edge by its offset".into(),
                            );
                        }
                        if reduce {
                            validate_reduce_execution(
                                program,
                                template.mode,
                                command,
                                side,
                                lots,
                                price,
                            )?;
                            continue;
                        }
                        for link in &command.wealth_links {
                            let fill = program
                                .edge_wealth
                                .iter()
                                .find(|a| {
                                    a.mode == link.mode
                                        && a.flow == link.flow
                                        && a.label == link.label
                                })
                                .and_then(|a| a.paths.get(link.path))
                                .and_then(|p| p.fills.get(link.fill))
                                .ok_or("template edge wealth fill missing")?;
                            // Every live order has its own submitted price coordinate.
                            if fill.side != side
                                || fill.lots != lots
                                || fill.edge_axis != price.axis
                                || fill.edge_offset_ticks != 0
                            {
                                return Err(
                                    "execution template and edge wealth kernel disagree".into()
                                );
                            }
                        }
                        continue;
                    }
                    for link in &command.wealth_links {
                        let attachment = program
                            .joint_wealth
                            .iter()
                            .find(|a| {
                                a.mode == link.mode && a.flow == link.flow && a.label == link.label
                            })
                            .ok_or("template wealth attachment missing")?;
                        let fill = attachment
                            .paths
                            .get(link.path)
                            .and_then(|p| p.fills.get(link.fill))
                            .ok_or("template wealth fill missing")?;
                        if fill.side != side
                            || fill.lots != lots
                            || fill.price_axis != Some(price.axis)
                            || fill.price_ticks != price.offset_ticks as f64
                        {
                            return Err(
                                "execution template and joint wealth kernel disagree".into()
                            );
                        }
                    }
                } else if !command.wealth_links.is_empty() {
                    return Err("cancel template cannot invent a fill reward".into());
                }
            }
        }
        if self.catalog.is_some() {
            self.validate_catalog_with_templates(program, &templates)?;
        }
        Ok(())
    }

    fn template_index(&self) -> TemplateIndex<'_> {
        let mut templates = TemplateIndex::with_capacity(self.templates.len());
        for template in &self.templates {
            templates
                .entry((template.mode, template.action_id.as_str()))
                .or_insert(template);
        }
        templates
    }

    /// The catalog's modes for `program`, checked against it: the binding
    /// names exactly these modes in this order, every intervention is a
    /// template that moves to the mode its commands prepare, and every
    /// observation keeps its mode unless its label names the destination.
    pub fn validate_catalog(&self, program: &Program) -> Result<Vec<CatalogMode>> {
        Ok(self
            .validate_catalog_with_templates(program, &self.template_index())?
            .to_vec())
    }

    fn validate_catalog_with_templates(
        &self,
        program: &Program,
        templates: &TemplateIndex<'_>,
    ) -> Result<std::sync::Arc<[CatalogMode]>> {
        let catalog = self.catalog.as_ref().ok_or("execution catalog missing")?;
        let lot = program
            .contract
            .as_ref()
            .ok_or("execution catalog requires the contract units")?
            .units()
            .lot;
        if program
            .binding
            .features
            .iter()
            .any(|f| matches!(f, Feature::Inventory))
        {
            return Err(
                "execution catalog carries inventory in the mode; Inventory must not be a bound feature"
                    .into(),
            );
        }
        if self.maximum_slots != catalog.sides.len() {
            return Err("execution slot count differs from catalog".into());
        }
        let derived = catalog.derived_catalog(lot)?;
        let modes = &derived.modes;
        if modes
            .iter()
            .any(|mode| mode.commands.len() > self.maximum_commands)
        {
            return Err("catalog pending command count exceeds execution capacity".into());
        }
        if program.modes.len() != modes.len()
            || program
                .binding
                .mode_signatures
                .iter()
                .map(String::as_str)
                .ne(modes.iter().map(|mode| mode.signature.as_str()))
        {
            return Err(
                "binding mode signatures are not the execution catalog (count, order or content)"
                    .into(),
            );
        }
        let mut by_name = std::collections::HashMap::with_capacity(modes.len());
        for (index, mode) in modes.iter().enumerate() {
            by_name.entry(mode.name.as_str()).or_insert(index);
        }
        for (m, mode) in program.modes.iter().enumerate() {
            for intervention in &mode.interventions {
                let template = templates
                    .get(&(m, intervention.id.as_str()))
                    .ok_or("catalog intervention without an execution template")?;
                let next = catalog.after(&modes[m], &template.commands)?;
                let key = catalog.execution_key(
                    lot,
                    next.inventory_lots,
                    &next.sides,
                    &next.commands,
                )?;
                let destination = *derived
                    .by_state
                    .get(&key)
                    .ok_or("template destination outside the execution catalog")?;
                if intervention.reset.mode != destination {
                    return Err(
                        "intervention does not reset to the mode its template prepares".into(),
                    );
                }
            }
            for flow in &mode.flows {
                if templates.contains_key(&(m, flow.id.as_str())) {
                    return Err("a flow cannot carry an execution template".into());
                }
                for observation in flow
                    .observations
                    .iter()
                    .chain(flow.scheduled.iter().flat_map(|s| &s.observations))
                {
                    let destination = match observation.label.split_once(EXECUTION_LABEL_SEPARATOR)
                    {
                        Some((_, name)) => *by_name
                            .get(name)
                            .ok_or("execution label names a mode outside the catalog")?,
                        None => m,
                    };
                    if observation.reset.mode != destination {
                        return Err(
                            "observation reset disagrees with the execution mode its label names"
                                .into(),
                        );
                    }
                }
            }
        }
        Ok(modes.clone())
    }
    /// The same command order used by catalog signatures and CommandPrice.
    /// Only absolute identities are removed. Unknown execution phases remain
    /// an error; a missing or failed dependency is never treated as confirmed.
    pub fn pending_commands(state: &State) -> Result<Vec<(u64, CatalogCommand)>> {
        let pending = unresolved_intents(state)?;
        let mut active = std::collections::BTreeMap::new();
        for side in [-1_i8, 1] {
            for (index, (id, _)) in state
                .orders
                .iter()
                .filter(|(id, order)| {
                    order.order.side == i64::from(side)
                        && !order.order.terminal
                        && !known_terminal(state, **id, order)
                })
                .enumerate()
            {
                active.insert(*id, CatalogOrderRef::Active { side, index });
            }
        }
        let order_id = |id: u64, action: &Action| match action {
            Action::Post { key, .. } | Action::Cancel { key } | Action::Amend { key, .. } => key.id,
            Action::Reduce { .. } => id,
        };
        // Rank absent order identities by first reference in command order.
        // This remains computable when a fill removes an active order; numeric
        // interleaving between vanished orders and current ranks is irrelevant.
        let mut absent = std::collections::BTreeMap::new();
        for (command, _) in &pending {
            let target = order_id(command.command.id, &command.command.action);
            if !active.contains_key(&target) && !absent.contains_key(&target) {
                absent.insert(target, absent.len());
            }
        }
        let mut result = Vec::with_capacity(pending.len());
        for (intent, after_ack) in pending {
            let id = intent.command.id;
            let target = order_id(id, &intent.command.action);
            let order = match active.get(&target) {
                Some(order) => order.clone(),
                None => CatalogOrderRef::Absent {
                    index: *absent.get(&target).ok_or("unbound absent command order")?,
                },
            };
            let side_of = || -> Result<i8> {
                i8::try_from(
                    state
                        .orders
                        .get(&target)
                        .ok_or("command target lacks authoritative order facts")?
                        .order
                        .side,
                )
                .map_err(|_| "invalid command target side".into())
            };
            let generation = |value: u64| -> Result<i64> {
                let current = state
                    .orders
                    .get(&target)
                    .map_or(value, |order| order.generation);
                i64::try_from(i128::from(value) - i128::from(current))
                    .map_err(|_| "command generation difference overflow".into())
            };
            let action = match &intent.command.action {
                Action::Post { side, lots, .. } => CatalogCommandAction::Post {
                    order,
                    side: *side,
                    lots: *lots,
                },
                Action::Cancel { key } => CatalogCommandAction::Cancel {
                    order,
                    side: side_of()?,
                    generation_offset: generation(key.generation)?,
                },
                Action::Amend {
                    key,
                    new_generation,
                    total_lots,
                    ..
                } => CatalogCommandAction::Amend {
                    order,
                    side: side_of()?,
                    generation_offset: generation(key.generation)?,
                    new_generation_offset: generation(*new_generation)?,
                    total_lots: *total_lots,
                },
                Action::Reduce { side, lots, limit } => CatalogCommandAction::Reduce {
                    order,
                    side: *side,
                    lots: *lots,
                    limit: limit.is_some(),
                },
            };
            result.push((
                id,
                CatalogCommand {
                    action,
                    status: intent.status,
                    after_ack,
                },
            ));
        }
        Ok(result)
    }
    /// Frozen limit ticks in Core command order. A missing limit is meaningful
    /// for cancellation and for an unpriced reduce request.
    pub fn pending_command_prices(state: &State) -> Result<Vec<Option<f64>>> {
        unresolved_intents(state)?.into_iter().map(|(intent, _)| {
            let price = match &intent.command.action {
                Action::Post { price, .. } | Action::Amend { price, .. } => Some(*price),
                Action::Reduce { limit, .. } => *limit,
                Action::Cancel { .. } => None,
            };
            if price.is_some_and(|p| p <= 0 || p > 9_007_199_254_740_991) {
                return Err("pending command price is not an exact positive binary64 tick".into());
            }
            Ok(price.map(|p| p as f64))
        }).collect()
    }
    pub fn signature(&self, state: &State, features: &[Feature]) -> Result<String> {
        self.state_key(state, features)?.signature()
    }

    fn state_key(&self, state: &State, features: &[Feature]) -> Result<ExecutionModeKey> {
        let active: Vec<_> = state
            .orders
            .iter()
            .filter(|(id, o)| !o.order.terminal && !known_terminal(state, **id, o))
            .collect();
        if active.len() > self.maximum_slots {
            return Err("active execution slots outside released domain".into());
        }
        // Slot rank is deterministic within side. Economic prices/inventory must
        // bind continuous coordinates, so administrative ids do not multiply modes.
        let mut slots: Vec<SlotKey> = Vec::new();
        for side in [-1, 1] {
            for (rank, (_, o)) in active
                .iter()
                .filter(|(_, o)| o.order.side == side)
                .enumerate()
            {
                if !features.iter().any(|f| match f {
                    Feature::SlotPrice { side: s, index } => {
                        i64::from(*s) == side && *index == rank
                    }
                    Feature::QuoteEdge { side: s, rank: r } => i64::from(*s) == side && *r == rank,
                    _ => false,
                }) {
                    return Err(
                        "active template slot lacks an authoritative price coordinate".into(),
                    );
                }
                slots.push((
                    side,
                    rank,
                    o.order.total,
                    o.order.filled,
                    o.order.pending,
                    o.reduce_only,
                ));
            }
        }
        let inventory = if features.iter().any(|f| matches!(f, Feature::Inventory)) {
            None
        } else {
            Some(state.ledger.position)
        };
        let commands = Self::pending_commands(state)?;
        if commands.len() > self.maximum_commands {
            return Err("pending execution commands outside released domain".into());
        }
        for (index, (_, command)) in commands.iter().enumerate() {
            if command.action.has_price()
                && !features.iter().any(
                    |feature| matches!(feature, Feature::CommandPrice { index: i } if *i == index),
                )
            {
                return Err("unresolved priced command lacks its frozen price coordinate".into());
            }
        }
        Ok(ExecutionModeKey {
            inventory_atoms: inventory,
            slots,
            commands: commands.into_iter().map(|(_, command)| command).collect(),
        })
    }
    /// Index and name of the catalog mode of the authoritative execution
    /// state, or None without a catalog.
    pub fn catalog_mode(
        &self,
        state: &State,
        features: &[Feature],
    ) -> Result<Option<(usize, String)>> {
        let Some(catalog) = &self.catalog else {
            return Ok(None);
        };
        let key = self.state_key(state, features)?;
        let mode = catalog
            .state_mode(state.config.contract.units().lot, &key)?
            .ok_or("authoritative execution state outside the execution catalog")?;
        Ok(Some(mode))
    }
    /// The plan of action `id` in `mode`. A price on an axis bound to
    /// `Feature::QuoteEdge` (`features[axis - hidden_offset]`) is the
    /// authoritative best price of its side plus the template offset.
    /// Materialize one command bundle without peeking at an artificial
    /// preparation deadline. The online caller runs the real Core prefix
    /// and checks its resulting execution state against the joint kernel.
    pub(super) fn instantiate_commands(
        &self,
        mode: usize,
        id: &str,
        information: &qvi::State,
        state: &State,
        features: &[Feature],
        hidden_offset: usize,
    ) -> Result<Option<Plan>> {
        if information.mode != mode {
            return Err("execution template uses another information mode".into());
        }
        let book = |price: &Price| -> Option<(i8, &State)> {
            match price
                .axis
                .checked_sub(hidden_offset)
                .and_then(|i| features.get(i))
            {
                Some(Feature::QuoteEdge { side, .. }) => Some((*side, state)),
                _ => None,
            }
        };
        let Some(template) = self
            .templates
            .iter()
            .find(|t| t.mode == mode && t.action_id == id)
        else {
            return Ok(None);
        };
        template.validate_dependencies()?;
        if template.commands.len() > self.maximum_commands {
            return Err("template command capacity exceeded".into());
        }
        // One fresh namespace prevents a Reduce command identity from
        // colliding with a Post order identity in the same or an earlier plan.
        let mut next = state
            .commands
            .keys()
            .chain(state.orders.keys())
            .copied()
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("template identity exhausted")?;
        let mut plan = Plan::default();
        let mut touched = std::collections::BTreeSet::new();
        for command in &template.commands {
            let action = match &command.action {
                TemplateAction::Post { side, price, lots } => {
                    let live = state.orders.values().filter(|o| !o.order.terminal).count();
                    let immediate = plan
                        .commands
                        .iter()
                        .filter(|c: &&Command| {
                            c.after_ack.is_empty()
                                && matches!(c.action, Action::Post { .. } | Action::Reduce { .. })
                        })
                        .count();
                    if command.after_ack.is_empty() && live + immediate >= self.maximum_slots {
                        return Err("template live slot capacity exceeded".into());
                    }
                    let order_id = next;
                    Action::Post {
                        key: OrderKey {
                            id: order_id,
                            generation: 1,
                        },
                        side: *side,
                        price: price.resolve(information, book(price))?,
                        lots: *lots,
                    }
                }
                TemplateAction::Cancel { slot } => {
                    let (id, o) = slot.order(state)?;
                    if !touched.insert(id) {
                        return Err("template commands overlap the same slot".into());
                    }
                    Action::Cancel {
                        key: OrderKey {
                            id,
                            generation: o.generation,
                        },
                    }
                }
                TemplateAction::Amend {
                    slot,
                    price,
                    total_lots,
                } => {
                    let (id, o) = slot.order(state)?;
                    if !touched.insert(id) {
                        return Err("template commands overlap the same slot".into());
                    }
                    Action::Amend {
                        key: OrderKey {
                            id,
                            generation: o.generation,
                        },
                        new_generation: o
                            .generation
                            .checked_add(1)
                            .ok_or("order generation exhausted")?,
                        price: price.resolve(information, book(price))?,
                        total_lots: *total_lots,
                    }
                }
                TemplateAction::Reduce { side, lots, price } => Action::Reduce {
                    side: *side,
                    lots: *lots,
                    limit: Some(price.resolve(information, book(price))?),
                },
            };
            let after_ack = command
                .after_ack
                .iter()
                .map(|index| {
                    plan.commands
                        .get(*index)
                        .map(|c| c.id)
                        .ok_or_else(|| "template dependency index absent".to_string())
                })
                .collect::<Result<Vec<_>>>()?;
            plan.commands.push(Command {
                id: next,
                after_ack,
                action,
            });
            next = next
                .checked_add(1)
                .ok_or("template command identity exhausted")?;
        }
        plan.validate()?;
        Ok(Some(plan))
    }
}

impl Execution {
    /// Read observable order identities and generations from the Core. The side
    /// layout only determines the addresses used by the existing price fields.
    pub fn joint_order_bindings(
        &self,
        state: &State,
        _features: &[Feature],
    ) -> Result<Vec<Option<super::belief_qvi::JointOrderBinding>>> {
        let active = ActiveOrders::from_state(state)?;
        let mut sides = self.catalog.as_ref().map(|catalog| catalog.sides.clone()).unwrap_or_default();
        for side in [-1, 1] {
            let count = active.sides[usize::from(side > 0)].len();
            let allocated = sides.iter().filter(|&&s| s == side).count();
            sides.extend(std::iter::repeat_n(side, count.saturating_sub(allocated)));
        }
        let mut ranks = [0; 2];
        let mut result = Vec::with_capacity(sides.len());
        for side in sides {
            let rank = &mut ranks[usize::from(side > 0)];
            let binding = active.order(side, *rank).map(|(id, order)| -> Result<_> {
                Ok(super::belief_qvi::JointOrderBinding {
                    key: super::belief_qvi::JointOrderIdentity::Canonical(OrderKey {
                        id,
                        generation: order.generation,
                    }),
                    side,
                    price_atoms: Some(known_order_price(state, id)?),
                })
            }).transpose()?;
            result.push(binding);
            *rank += 1;
        }
        Ok(result)
    }
    /// Exact immutable request identities and result generations, including
    /// Waiting intents that have not created an order in the Core yet.
    pub fn joint_command_bindings(
        &self,
        state: &State,
    ) -> Result<Vec<super::belief_qvi::JointCommandBinding>> {
        use super::belief_qvi::{
            JointCommandBinding, JointCommandIdentity, JointOrderBinding, JointOrderIdentity,
        };
        unresolved_intents(state)?
            .into_iter()
            .map(|(intent, _)| {
                let id = intent.command.id;
                let price = |ticks: i64| {
                    ticks
                        .checked_mul(state.config.contract.units().tick)
                        .ok_or_else(|| "joint command price overflow".to_string())
                };
                let target = |key: &OrderKey| -> Result<JointOrderBinding> {
                    let order = state
                        .orders
                        .get(&key.id)
                        .ok_or("joint command target order absent")?;
                    Ok(JointOrderBinding {
                        key: JointOrderIdentity::Canonical(key.clone()),
                        side: i8::try_from(order.order.side)
                            .map_err(|_| "joint target side overflow")?,
                        price_atoms: Some(intent.previous_price.unwrap_or(order.price)),
                    })
                };
                let (target, result) = match &intent.command.action {
                    Action::Post {
                        key,
                        side,
                        price: ticks,
                        ..
                    } => (
                        None,
                        Some(JointOrderBinding {
                            key: JointOrderIdentity::Canonical(key.clone()),
                            side: *side,
                            price_atoms: Some(price(*ticks)?),
                        }),
                    ),
                    Action::Cancel { key } => (Some(target(key)?), None),
                    Action::Amend {
                        key,
                        new_generation,
                        price: ticks,
                        ..
                    } => {
                        let old = target(key)?;
                        let new = JointOrderBinding {
                            key: JointOrderIdentity::Canonical(OrderKey {
                                id: key.id,
                                generation: *new_generation,
                            }),
                            side: old.side,
                            price_atoms: Some(price(*ticks)?),
                        };
                        (Some(old), Some(new))
                    }
                    Action::Reduce { side, limit, .. } => (
                        None,
                        Some(JointOrderBinding {
                            key: JointOrderIdentity::Canonical(OrderKey { id, generation: 0 }),
                            side: *side,
                            price_atoms: limit.map(price).transpose()?,
                        }),
                    ),
                };
                Ok(JointCommandBinding {
                    identity: JointCommandIdentity::Canonical(id),
                    target,
                    result,
                })
            })
            .collect()
    }
    /// Bind newly prepared orders after a common action. Existing physical
    /// bindings, including unreported partial fills, survive unchanged.
    pub fn bind_joint_execution(
        &self,
        state: &State,
        features: &[Feature],
        posterior: &mut super::belief_qvi::JointPosterior,
    ) -> Result<()> {
        use super::belief_qvi::{JointCommandIdentity, JointOrderIdentity};
        let actual_commands = self.joint_command_bindings(state)?;
        if posterior.known_commands.len() != actual_commands.len() {
            return Err("known joint command cardinality differs from Core".into());
        }
        let offset = posterior
            .known_coordinates
            .len()
            .checked_sub(features.len())
            .ok_or("known joint command coordinate dimension mismatch")?;
        let command_prices = Self::pending_command_prices(state)?;
        for (axis, feature) in features.iter().enumerate() {
            if let Feature::CommandPrice { index } = feature {
                if let Some(price) = command_prices.get(*index).copied().flatten() {
                    if posterior.known_coordinates[offset + axis] != price {
                        return Err(
                            "joint frozen command price differs from prepared Core intent".into(),
                        );
                    }
                }
            }
        }
        let mut order_map = Vec::new();
        for (old, actual) in posterior.known_commands.iter().zip(&actual_commands) {
            if matches!(old.identity, JointCommandIdentity::Canonical(_))
                && old.identity != actual.identity
            {
                return Err("canonical command identity changed while binding".into());
            }
            for (before, after) in [(&old.target, &actual.target), (&old.result, &actual.result)] {
                match (before, after) {
                    (Some(before), Some(after)) => {
                        if before.side != after.side
                            || before.price_atoms.is_some()
                                && before.price_atoms != after.price_atoms
                            || matches!(before.key, JointOrderIdentity::Canonical(_))
                                && before.key != after.key
                        {
                            return Err(
                                "planned command order disagrees with prepared Core action".into(),
                            );
                        }
                        if let Some((_, previous)) =
                            order_map.iter().find(|(key, _)| *key == before.key)
                        {
                            if previous != after {
                                return Err("planned order has competing canonical bindings".into());
                            }
                        } else {
                            order_map.push((before.key.clone(), after.clone()));
                        }
                    }
                    (None, None) => {}
                    _ => return Err("planned command target/result shape differs from Core".into()),
                }
            }
        }
        let canonical = self.joint_order_bindings(state, features)?;
        if canonical.len() != posterior.known_order_keys.len() {
            return Err("known order layout differs from Core".into());
        }
        for (slot, prior) in posterior.known_order_keys.iter().enumerate() {
            let Some(prior) = prior else { continue };
            if matches!(prior.key, JointOrderIdentity::Planned { .. }) {
                let actual = canonical[slot].as_ref().ok_or("prepared Core order absent")?;
                if prior.side != actual.side {
                    return Err("prepared Core order side differs".into());
                }
                match order_map.iter().find(|(key, _)| *key == prior.key) {
                    Some((_, expected)) if expected != actual => {
                        return Err("command and order bindings disagree".into());
                    }
                    Some(_) => {}
                    None => order_map.push((prior.key.clone(), actual.clone())),
                }
            }
        }
        let remap_order = |order: &mut super::belief_qvi::JointOrderBinding| {
            if let Some((_, actual)) = order_map.iter().find(|(key, _)| *key == order.key) {
                *order = actual.clone();
            }
        };
        for branch in &mut posterior.branches {
            for command in &mut branch.commands {
                if let Some(index) = posterior
                    .known_commands
                    .iter()
                    .position(|known| known.identity == command.identity)
                {
                    command.identity = actual_commands[index].identity.clone();
                    if let Some(order) = &mut command.target {
                        remap_order(order);
                    }
                    if let Some(order) = &mut command.result {
                        remap_order(order);
                    }
                } else if matches!(command.identity, JointCommandIdentity::Planned { .. }) {
                    return Err("physical planned command lacks canonical binding".into());
                }
            }
            for order in branch.order_keys.iter_mut().flatten() {
                remap_order(order);
                if matches!(order.key, JointOrderIdentity::Planned { .. }) {
                    return Err("physical planned order lacks a Core generation".into());
                }
            }
            for notification in &mut branch.pending {
                for fill in &mut notification.fills {
                    remap_order(&mut fill.order);
                }
                if let Some(completion) = &mut notification.completion {
                    remap_order(&mut completion.order);
                }
            }
        }
        for claim in &mut posterior.terminal_claims {
            remap_order(&mut claim.order);
        }
        posterior.known_commands = actual_commands;
        for claim in &posterior.terminal_claims {
            let super::belief_qvi::JointOrderIdentity::Canonical(key) = &claim.order.key else {
                return Err(
                    "prepared terminal claim lacks an authoritative order generation".into(),
                );
            };
            let managed = state
                .orders
                .get(&key.id)
                .ok_or("terminal claim canonical order missing")?;
            let report = state
                .terminal_reports
                .get(&key.id)
                .ok_or("terminal claim report missing")?;
            if report.order != *key
                || managed.generation != key.generation
                || report.total != claim.total_atoms
                || report.filled != claim.filled_atoms
                || managed.order.total != claim.total_atoms
                || managed.order.filled != claim.accounted_atoms
                || claim.order.side
                    != i8::try_from(managed.order.side)
                        .map_err(|_| "terminal order side invalid")?
                || claim.order.price_atoms != Some(managed.price)
            {
                return Err("terminal claim and canonical accounting/report differ".into());
            }
        }
        for (id, report) in &state.terminal_reports {
            let Some(managed) = state.orders.get(id) else {
                continue;
            };
            if managed.generation == report.order.generation
                && managed.order.filled < report.filled
                && !posterior.terminal_claims.iter().any(|claim| {
                    claim.order.key
                        == super::belief_qvi::JointOrderIdentity::Canonical(report.order.clone())
                })
            {
                return Err("unaccounted terminal report lacks a joint claim".into());
            }
        }
        posterior.known_order_keys = canonical;
        Ok(())
    }
}
