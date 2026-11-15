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
    pub templates: Vec<Template>,
    /// The finite execution mode set. Required by the release path for any
    /// program that can send a command (`compile::Program::compile_release`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<Catalog>,
}
/// Separator between the base label and the destination mode name of an
/// observation that changes the execution state.
pub const EXECUTION_LABEL_SEPARATOR: &str = "=>";
/// Label of a received batch `base` that moved the execution state to the
/// catalog mode named `destination`.
pub fn execution_label(base: &str, destination: &str) -> String {
    format!("{base}{EXECUTION_LABEL_SEPARATOR}{destination}")
}
/// Most modes a catalog may enumerate.
pub const MAXIMUM_CATALOG_MODES: usize = 4096;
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
/// Per slot and order total `T` lots the states include: empty; unresolved
/// completed commands; every placement/cancel state; and every amendment
/// target with the old total, fill count, and command status retained. Reduce
/// templates remain unsupported until their pending quantity is represented
/// in the mode signature. Exchange-unknown commands remain outside the
/// supported catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    /// One entry per logical order slot; 1 buys (bid), -1 sells (ask).
    /// Repeated sides allocate multiple ranked slots to that side.
    pub sides: Vec<i8>,
    /// Order totals a template may post, in lots.
    pub order_lots: Vec<i64>,
    /// Include in-flight amend states only when the released action set uses
    /// Amend. This keeps unrelated catalog state spaces small.
    #[serde(default)]
    pub amend: bool,
    pub minimum_inventory_lots: i64,
    pub maximum_inventory_lots: i64,
}
/// Kind of an unresolved command in an execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CommandKind {
    Post,
    Cancel,
    Amend,
}
impl CommandKind {
    fn name(self) -> &'static str {
        match self {
            CommandKind::Post => "post",
            CommandKind::Cancel => "cancel",
            CommandKind::Amend => "amend",
        }
    }
}
/// Pending command of an active order in an execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderPending {
    Resting,
    Place(CommandStatus),
    Cancel(CommandStatus),
    Amend {
        status: CommandStatus,
        new_total_lots: i64,
    },
}
/// Execution state of one side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideState {
    Empty,
    /// No active order, and an unresolved command whose order already
    /// completed (filled before its receipt).
    Orphan(CommandKind, CommandStatus),
    Order {
        total_lots: i64,
        filled_lots: i64,
        pending: OrderPending,
    },
}
impl SideState {
    fn command(&self) -> Option<(CommandKind, CommandStatus)> {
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
            } => {
                let pending = match pending {
                    OrderPending::Resting => "resting".into(),
                    OrderPending::Place(s) => format!("place-{}", status_name(s)),
                    OrderPending::Cancel(s) => format!("cancel-{}", status_name(s)),
                    OrderPending::Amend {
                        status,
                        new_total_lots,
                    } => format!("amend-{}/to-{new_total_lots}", status_name(status)),
                };
                format!("{filled_lots}/{total_lots}-{pending}")
            }
        }
    }
}
/// One mode of a catalog: its name (used in execution labels), its
/// signature (what [`Execution::signature`] returns for a matching
/// engine state) and its contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogMode {
    pub name: String,
    pub signature: String,
    pub inventory_lots: i64,
    /// One entry per catalog side, in catalog order.
    pub sides: Vec<(i8, SideState)>,
}
impl CatalogMode {
    /// Unresolved commands of this mode.
    pub fn commands(&self) -> usize {
        self.sides
            .iter()
            .filter(|(_, s)| s.command().is_some())
            .count()
    }
}
type SlotKey = (i64, usize, i64, i64, crate::orders::Pending, bool);
/// The one encoding of an execution mode, shared by the engine state
/// ([`Execution::signature`]) and the catalog. Every unresolved command
/// carries the side it acts on (a post's side, the side of the order a
/// cancel or amend names; 0 when that order is unknown), so that the same
/// command on the bid and on the ask are two modes.
fn encode(
    inventory: Option<i64>,
    slots: &[SlotKey],
    mut pending: Vec<(&'static str, i8, CommandStatus)>,
) -> Result<String> {
    pending.sort_by_key(|(category, side, status)| format!("{category}{side}{status:?}"));
    super::controller::fingerprint(&(inventory, slots, pending))
}
impl Catalog {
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
    fn side_states(&self) -> Vec<SideState> {
        use CommandStatus::{Attempted, Prepared};
        let mut states = vec![
            SideState::Empty,
            // A post the kernel holds unprepared (`CommandStatus::Waiting`:
            // account health stale, or a quote gate refusing it): no order
            // exists yet.
            SideState::Orphan(CommandKind::Post, CommandStatus::Waiting),
            SideState::Orphan(CommandKind::Post, Attempted),
            SideState::Orphan(CommandKind::Cancel, CommandStatus::Waiting),
            SideState::Orphan(CommandKind::Cancel, Prepared),
            SideState::Orphan(CommandKind::Cancel, Attempted),
        ];
        if self.amend {
            states.extend([
                SideState::Orphan(CommandKind::Amend, CommandStatus::Waiting),
                SideState::Orphan(CommandKind::Amend, Prepared),
                SideState::Orphan(CommandKind::Amend, Attempted),
            ]);
        }
        for &total_lots in &self.order_lots {
            states.push(SideState::Order {
                total_lots,
                filled_lots: 0,
                pending: OrderPending::Place(Prepared),
            });
            for filled_lots in 0..total_lots {
                for pending in [
                    OrderPending::Place(Attempted),
                    OrderPending::Resting,
                    OrderPending::Cancel(CommandStatus::Waiting),
                    OrderPending::Cancel(Prepared),
                    OrderPending::Cancel(Attempted),
                ] {
                    states.push(SideState::Order {
                        total_lots,
                        filled_lots,
                        pending,
                    });
                }
            }
            if self.amend {
                for &new_total_lots in &self.order_lots {
                    for filled_lots in 0..total_lots.min(new_total_lots) {
                        for status in [
                            CommandStatus::Waiting,
                            CommandStatus::Prepared,
                            CommandStatus::Attempted,
                        ] {
                            states.push(SideState::Order {
                                total_lots,
                                filled_lots,
                                pending: OrderPending::Amend {
                                    status,
                                    new_total_lots,
                                },
                            });
                        }
                    }
                }
            }
        }
        states
    }
    fn validate(&self) -> Result<()> {
        let mut lots = self.order_lots.clone();
        lots.sort_unstable();
        lots.dedup();
        if self.sides.is_empty()
            || self.sides.iter().any(|s| ![-1, 1].contains(s))
            || self.order_lots.is_empty()
            || lots.len() != self.order_lots.len()
            || self.order_lots.iter().any(|l| *l <= 0 || *l > 1_000)
            || self.minimum_inventory_lots > self.maximum_inventory_lots
            || self.minimum_inventory_lots < -1_000_000
            || self.maximum_inventory_lots > 1_000_000
        {
            return Err("invalid execution mode catalog".into());
        }
        Ok(())
    }
    /// Signature of the execution state `sides` at `inventory_lots`.
    fn signature(
        &self,
        lot: i64,
        inventory_lots: i64,
        sides: &[(i8, SideState)],
    ) -> Result<String> {
        let atoms = |lots: i64| lots.checked_mul(lot).ok_or("catalog quantity overflow");
        let mut slots = Vec::new();
        let mut pending = Vec::new();
        // Engine order: ask side (-1) before bid side (1).
        let mut ordered = sides.to_vec();
        ordered.sort_by_key(|(side, _)| *side);
        let mut ranks = std::collections::BTreeMap::<i8, usize>::new();
        for (side, state) in &ordered {
            if let Some((kind, status)) = state.command() {
                pending.push((kind.name(), *side, status));
            }
            if let SideState::Order {
                total_lots,
                filled_lots,
                pending: p,
            } = state
            {
                // Active orders are ranked by their relative order identity;
                // empty catalog positions do not create gaps in that rank.
                let rank = ranks.entry(*side).or_default();
                let slot_rank = *rank;
                *rank += 1;
                let p = match p {
                    OrderPending::Resting => crate::orders::Pending::None,
                    OrderPending::Place(_) => crate::orders::Pending::Place,
                    OrderPending::Cancel(CommandStatus::Waiting) => crate::orders::Pending::None,
                    OrderPending::Cancel(_) => crate::orders::Pending::Cancel,
                    OrderPending::Amend { new_total_lots, .. } => crate::orders::Pending::Amend {
                        new_total: *new_total_lots,
                    },
                };
                slots.push((
                    i64::from(*side),
                    slot_rank,
                    atoms(*total_lots)?,
                    atoms(*filled_lots)?,
                    p,
                    false,
                ));
            }
        }
        encode(Some(atoms(inventory_lots)?), &slots, pending)
    }
    fn name(inventory_lots: i64, sides: &[(i8, SideState)]) -> String {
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
        name
    }
    /// Every mode of the catalog, in its canonical order (inventory, then
    /// side states in catalog order). Two states with the same signature
    /// (an orphan command on either side) are one mode, the first kept.
    pub fn modes(&self, lot: i64) -> Result<Vec<CatalogMode>> {
        self.validate()?;
        if lot <= 0 {
            return Err("invalid catalog lot".into());
        }
        // Bound the Cartesian product before allocating per-fill amendment
        // states. A valid but oversized catalog must fail closed in bounded
        // time and memory.
        let mut side_state_count = if self.amend { 9u128 } else { 6u128 };
        for &total in &self.order_lots {
            let mut slot_states = 1u128
                .checked_add(5 * total as u128)
                .ok_or("execution slot mode count overflow")?;
            if self.amend {
                for &new_total in &self.order_lots {
                    slot_states = slot_states
                        .checked_add(3 * total.min(new_total) as u128)
                        .ok_or("execution slot mode count overflow")?;
                }
            }
            side_state_count = side_state_count
                .checked_add(slot_states)
                .ok_or("execution slot mode count overflow")?;
        }
        let inventory_modes =
            self.maximum_inventory_lots
                .checked_sub(self.minimum_inventory_lots)
                .and_then(|span| span.checked_add(1))
                .ok_or("execution inventory mode count overflow")? as u128;
        let slot_count = u32::try_from(self.sides.len())
            .map_err(|_| "execution slot count exceeds catalog limit")?;
        let slot_modes = side_state_count
            .checked_pow(slot_count)
            .ok_or("execution slot mode count overflow")?;
        let count = inventory_modes
            .checked_mul(slot_modes)
            .ok_or("execution mode count overflow")?;
        if count > MAXIMUM_CATALOG_MODES as u128 {
            return Err(format!(
                "execution mode catalog of {count} modes exceeds {MAXIMUM_CATALOG_MODES}"
            ));
        }
        let states = self.side_states();
        let mut modes = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for inventory_lots in self.minimum_inventory_lots..=self.maximum_inventory_lots {
            let mut combinations: Vec<Vec<(i8, SideState)>> = vec![vec![]];
            for side in &self.sides {
                combinations = combinations
                    .into_iter()
                    .flat_map(|prefix| {
                        states.iter().map(move |s| {
                            let mut next = prefix.clone();
                            next.push((*side, *s));
                            next
                        })
                    })
                    .collect();
            }
            for sides in combinations {
                let sides = self.canonical_slots(&sides);
                let signature = self.signature(lot, inventory_lots, &sides)?;
                if seen.insert(signature.clone()) {
                    modes.push(CatalogMode {
                        name: Self::name(inventory_lots, &sides),
                        signature,
                        inventory_lots,
                        sides,
                    });
                }
            }
        }
        Ok(modes)
    }
    /// The mode right after `commands` of a template are prepared in
    /// `mode`, or why the template is outside the catalog.
    fn after(
        &self,
        mode: &CatalogMode,
        commands: &[TemplateCommand],
    ) -> Result<(i64, Vec<(i8, SideState)>)> {
        let mut sides = mode.sides.clone();
        for command in commands {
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
                            SideState::Order {
                                total_lots,
                                filled_lots,
                                ..
                            } => sum
                                .checked_add(total_lots - filled_lots)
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
                        } => {
                            *state = SideState::Order {
                                total_lots: *total_lots,
                                filled_lots: *filled_lots,
                                pending: OrderPending::Cancel(CommandStatus::Prepared),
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
                    if !self.amend {
                        return Err(
                            "amend template requires amend states in the execution catalog".into(),
                        );
                    }
                    if !self.order_lots.contains(total_lots) {
                        return Err("amend template lots outside the execution catalog".into());
                    }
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
                        .ok_or("amend template side outside the execution catalog")?;
                    match state {
                        SideState::Order {
                            total_lots: current_total_lots,
                            filled_lots,
                            pending: OrderPending::Resting,
                        } if *total_lots > *filled_lots => {
                            let current_total_lots = *current_total_lots;
                            let filled_lots = *filled_lots;
                            *state = SideState::Order {
                                total_lots: current_total_lots,
                                filled_lots,
                                pending: OrderPending::Amend {
                                    status: CommandStatus::Prepared,
                                    new_total_lots: *total_lots,
                                },
                            };
                        }
                        _ => {
                            return Err(
                                "amend template in a mode without a resting order on its slot"
                                    .into(),
                            );
                        }
                    }
                }
                TemplateAction::Reduce { .. } => {
                    return Err("the execution catalog does not support reduce templates".into());
                }
            }
        }
        Ok((mode.inventory_lots, sides))
    }
}
impl Slot {
    pub fn order<'a>(&self, state: &'a State) -> Result<(u64, &'a crate::engine::ManagedOrder)> {
        if ![-1, 1].contains(&self.side) {
            return Err("invalid logical slot side".into());
        }
        state
            .orders
            .iter()
            .filter(|(_, o)| !o.order.terminal && o.order.side == i64::from(self.side))
            .nth(self.index)
            .map(|(id, o)| (*id, o))
            .ok_or_else(|| "active logical order slot absent".into())
    }
}
impl Execution {
    pub fn validate(&self, program: &Program) -> Result<()> {
        if self.maximum_slots == 0 || self.templates.is_empty() {
            return Err("missing finite execution template domain".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for template in &self.templates {
            if !seen.insert((template.mode, &template.action_id))
                || template.commands.is_empty()
                || template.commands.len() > self.maximum_slots
            {
                return Err("duplicate or unbounded action template".into());
            }
            let mode = program
                .modes
                .get(template.mode)
                .ok_or("template mode missing")?;
            let plan = mode
                .flows
                .iter()
                .find(|f| f.id == template.action_id)
                .map(|f| &f.plan)
                .or_else(|| {
                    mode.interventions
                        .iter()
                        .find(|i| i.id == template.action_id)
                        .map(|i| &i.plan)
                })
                .ok_or("template action absent from joint model")?;
            if !plan.commands.is_empty() {
                return Err("template action must not retain a second absolute plan".into());
            }
            for command in &template.commands {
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
                    if ![-1, 1].contains(&side) || lots <= 0 || command.wealth_links.is_empty() {
                        return Err("template lacks self-financing execution price proof".into());
                    }
                    let feature = price
                        .axis
                        .checked_sub(program.hidden_states - 1)
                        .and_then(|i| program.binding.features.get(i));
                    let edge =
                        matches!(feature, Some(Feature::QuoteEdge { side: s }) if *s == side);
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
                        let coupled = reset
                            .couplings
                            .get(price.axis)
                            .is_some_and(|row| row.iter().any(|v| *v != 0.0));
                        if reset.scale.get(price.axis) != Some(&1.0)
                            || reset.shift.get(price.axis) != Some(&expected)
                            || coupled
                        {
                            return Err(
                                "edge template's reset does not move the edge by its offset".into(),
                            );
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
                            if fill.side != side
                                || fill.lots != lots
                                || fill.edge_axis != price.axis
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
            self.validate_catalog(program)?;
        }
        Ok(())
    }
    /// The catalog's modes for `program`, checked against it: the binding
    /// names exactly these modes in this order, every intervention is a
    /// template that moves to the mode its commands prepare, and every
    /// observation keeps its mode unless its label names the destination.
    pub fn validate_catalog(&self, program: &Program) -> Result<Vec<CatalogMode>> {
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
        let modes = catalog.modes(lot)?;
        let signatures: Vec<_> = modes.iter().map(|m| m.signature.clone()).collect();
        if program.binding.mode_signatures != signatures || program.modes.len() != modes.len() {
            return Err(
                "binding mode signatures are not the execution catalog (count, order or content)"
                    .into(),
            );
        }
        let index = |sides: &[(i8, SideState)], inventory: i64| -> Result<usize> {
            let signature = catalog.signature(lot, inventory, sides)?;
            signatures
                .iter()
                .position(|s| *s == signature)
                .ok_or_else(|| "template destination outside the execution catalog".into())
        };
        for (m, mode) in program.modes.iter().enumerate() {
            for intervention in &mode.interventions {
                let template = self
                    .templates
                    .iter()
                    .find(|t| t.mode == m && t.action_id == intervention.id)
                    .ok_or("catalog intervention without an execution template")?;
                let (inventory, sides) = catalog.after(&modes[m], &template.commands)?;
                if intervention.reset.mode != index(&sides, inventory)? {
                    return Err(
                        "intervention does not reset to the mode its template prepares".into(),
                    );
                }
            }
            for flow in &mode.flows {
                if self
                    .templates
                    .iter()
                    .any(|t| t.mode == m && t.action_id == flow.id)
                {
                    return Err("a flow cannot carry an execution template".into());
                }
                for observation in flow
                    .observations
                    .iter()
                    .chain(flow.scheduled.iter().flat_map(|s| &s.observations))
                {
                    let destination = match observation.label.split_once(EXECUTION_LABEL_SEPARATOR)
                    {
                        Some((_, name)) => modes
                            .iter()
                            .position(|c| c.name == name)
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
        Ok(modes)
    }
    pub fn signature(&self, state: &State, features: &[Feature]) -> Result<String> {
        let active: Vec<_> = state
            .orders
            .iter()
            .filter(|(_, o)| !o.order.terminal)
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
                    Feature::QuoteEdge { side: s } => i64::from(*s) == side && rank == 0,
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
        let mut pending = Vec::new();
        for c in state.commands.values().filter(|c| {
            !matches!(
                c.status,
                CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned
            )
        }) {
            let side_of = |id: u64| {
                state
                    .orders
                    .get(&id)
                    .map_or(0, |o| i8::try_from(o.order.side).unwrap_or(0))
            };
            let (category, side) = match &c.command.action {
                Action::Post { side, .. } => ("post", *side),
                Action::Cancel { key } => ("cancel", side_of(key.id)),
                Action::Amend { key, .. } => ("amend", side_of(key.id)),
                Action::Reduce { side, .. } => ("reduce", *side),
            };
            pending.push((category, side, c.status));
        }
        encode(inventory, &slots, pending)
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
        let signature = self.signature(state, features)?;
        let modes = catalog.modes(state.config.contract.units().lot)?;
        let (index, mode) = modes
            .iter()
            .enumerate()
            .find(|(_, m)| m.signature == signature)
            .ok_or("authoritative execution state outside the execution catalog")?;
        Ok(Some((index, mode.name.clone())))
    }
    /// The plan of action `id` in `mode`. A price on an axis bound to
    /// `Feature::QuoteEdge` (`features[axis - hidden_offset]`) is the
    /// authoritative best price of its side plus the template offset.
    pub fn instantiate(
        &self,
        mode: usize,
        id: &str,
        information: &qvi::State,
        state: &State,
        features: &[Feature],
        hidden_offset: usize,
    ) -> Result<Option<Plan>> {
        let book = |price: &Price| -> Option<(i8, &State)> {
            match price
                .axis
                .checked_sub(hidden_offset)
                .and_then(|i| features.get(i))
            {
                Some(Feature::QuoteEdge { side }) => Some((*side, state)),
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
        let mut next = state
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("template command identity exhausted")?;
        let mut next_order = state
            .orders
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("template order identity exhausted")?;
        let mut plan = Plan::default();
        let mut touched = std::collections::BTreeSet::new();
        for command in &template.commands {
            let action = match &command.action {
                TemplateAction::Post { side, price, lots } => {
                    let live = state.orders.values().filter(|o| !o.order.terminal).count();
                    if live + plan.commands.len() >= self.maximum_slots {
                        return Err("template live slot capacity exceeded".into());
                    }
                    let order_id = next_order;
                    next_order = next_order
                        .checked_add(1)
                        .ok_or("template order identity exhausted")?;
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
            plan.commands.push(Command {
                id: next,
                after_ack: vec![],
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
#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Config, Intent, ManagedOrder};

    pub(super) fn state() -> State {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../../examples/binance-service.json"))
                .unwrap();
        let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
        State::new(config).unwrap()
    }
    pub(super) fn features() -> Vec<Feature> {
        vec![
            Feature::BestBid,
            Feature::SlotPrice { side: 1, index: 0 },
            Feature::SlotPrice { side: -1, index: 0 },
        ]
    }
    pub(super) fn order(
        side: i64,
        total: i64,
        filled: i64,
        pending: crate::orders::Pending,
    ) -> ManagedOrder {
        let mut order = crate::orders::Order::new(side, total).unwrap();
        if filled > 0 {
            order.fill(1, filled).unwrap();
        }
        order.pending = pending;
        ManagedOrder {
            order,
            generation: 1,
            price: 990,
            reduce_only: false,
        }
    }
    pub(super) fn intent(action: Action, status: CommandStatus) -> Intent {
        Intent {
            command: super::super::control::Command {
                id: 0,
                after_ack: vec![],
                action,
            },
            status,
            created_ns: 0,
            expires_ns: 1,
            rule_version: 1,
            account_version: 0,
            resolved_evidence: None,
            receipt: None,
            request_serial: None,
            previous_price: None,
        }
    }
    fn post(side: i8) -> Action {
        Action::Post {
            key: OrderKey {
                id: 1,
                generation: 1,
            },
            side,
            price: 198,
            lots: 2,
        }
    }
    fn cancel() -> Action {
        Action::Cancel {
            key: OrderKey {
                id: 1,
                generation: 1,
            },
        }
    }
    fn execution(sides: Vec<i8>) -> Execution {
        Execution {
            maximum_slots: sides.len(),
            templates: vec![],
            catalog: Some(Catalog {
                sides,
                order_lots: vec![2],
                amend: false,
                minimum_inventory_lots: -2,
                maximum_inventory_lots: 2,
            }),
        }
    }

    /// The catalog's signatures are the ones the engine state produces:
    /// identities, generations, prices and terminal history do not enter.
    #[test]
    fn catalog_signature_is_the_engine_execution_signature() {
        use crate::orders::Pending;
        let execution = execution(vec![1, -1]);
        let modes = execution.catalog.as_ref().unwrap().modes(1).unwrap();
        let lookup = |state: &State| execution.catalog_mode(state, &features()).unwrap().unwrap();
        let mut s = state();
        // Old terminal orders and resolved commands are history.
        let mut done = order(1, 2, 2, Pending::None);
        done.order.close_if_filled();
        s.orders.insert(7, done);
        s.commands
            .insert(3, intent(post(1), CommandStatus::Confirmed));
        s.ledger.position = 2;
        let (index, name) = lookup(&s);
        assert_eq!(name, "inv2|bid:empty|ask:empty");
        assert_eq!(modes[index].name, name);
        // A resting bid partially filled, under any identity and price.
        s.ledger.position = 1;
        let mut live = order(1, 2, 1, Pending::None);
        live.price = 12_345;
        live.generation = 9;
        s.orders.insert(42, live);
        assert_eq!(lookup(&s).1, "inv1|bid:1/2-resting|ask:empty");
        // An ask placed and sent, with its post command attempted.
        s.orders.insert(43, order(-1, 2, 0, Pending::Place));
        s.commands
            .insert(4, intent(post(-1), CommandStatus::Attempted));
        assert_eq!(lookup(&s).1, "inv1|bid:1/2-resting|ask:0/2-place-attempted");
        // A cancel prepared on the bid (the command names the bid's order:
        // its side is part of the mode).
        s.orders.get_mut(&42).unwrap().order.pending = Pending::Cancel;
        let cancel_bid = Action::Cancel {
            key: OrderKey {
                id: 42,
                generation: 9,
            },
        };
        s.commands
            .insert(5, intent(cancel_bid, CommandStatus::Prepared));
        assert_eq!(
            lookup(&s).1,
            "inv1|bid:1/2-cancel-prepared|ask:0/2-place-attempted"
        );
        // The bid completes while its cancel is still pending: an orphan.
        let bid = s.orders.get_mut(&42).unwrap();
        bid.order.fill(2, 1).unwrap();
        bid.order.close_if_filled();
        s.ledger.position = 2;
        assert_eq!(
            lookup(&s).1,
            "inv2|bid:done+cancel-prepared|ask:0/2-place-attempted"
        );
        // An orphan names its side.
        let mut t = state();
        t.ledger.position = 2;
        let mut gone = order(-1, 2, 2, Pending::Cancel);
        gone.order.close_if_filled();
        t.orders.insert(1, gone);
        t.commands
            .insert(1, intent(cancel(), CommandStatus::Attempted));
        assert_eq!(lookup(&t).1, "inv2|bid:empty|ask:done+cancel-attempted");
        // A post the kernel holds (waiting for health or a quote gate) is
        // its own mode on its side.
        let mut w = state();
        w.commands
            .insert(1, intent(post(-1), CommandStatus::Waiting));
        assert_eq!(lookup(&w).1, "inv0|bid:empty|ask:post-waiting");
        w.commands.get_mut(&1).unwrap().command.action = post(1);
        assert_eq!(lookup(&w).1, "inv0|bid:post-waiting|ask:empty");
        // Outside the catalog: an unknown command, or a second bid.
        s.commands
            .insert(6, intent(post(1), CommandStatus::Unknown));
        assert!(execution.catalog_mode(&s, &features()).is_err());
        s.commands.remove(&6);
        s.orders.insert(44, order(1, 2, 0, Pending::None));
        assert!(execution.catalog_mode(&s, &features()).is_err());
        // Without a catalog there is no catalog mode.
        let plain = Execution {
            catalog: None,
            ..execution
        };
        assert_eq!(plain.catalog_mode(&state(), &features()).unwrap(), None);
    }

    // ---- Slot, Price, validate, signature and instantiate ----

    fn information(coordinates: Vec<f64>) -> qvi::State {
        qvi::State {
            mode: 0,
            coordinates,
        }
    }
    #[test]
    fn slot_ranks_active_orders_by_side_and_skips_terminal_ones() {
        use crate::orders::Pending;
        let mut s = state();
        let mut done = order(1, 1, 1, Pending::None);
        done.order.close_if_filled();
        s.orders.insert(1, done);
        s.orders.insert(2, order(-1, 1, 0, Pending::None));
        s.orders.insert(3, order(1, 1, 0, Pending::None));
        s.orders.insert(4, order(1, 1, 0, Pending::None));
        let at = |side, index| Slot { side, index }.order(&s).map(|(id, _)| id);
        assert_eq!(at(1, 0).unwrap(), 3);
        assert_eq!(at(1, 1).unwrap(), 4);
        assert_eq!(at(-1, 0).unwrap(), 2);
        assert!(at(-1, 1).is_err());
        assert!(at(0, 0).is_err());
        assert!(at(2, 0).is_err());
    }
    #[test]
    fn template_price_is_an_exact_positive_tick_offset() {
        let price = |axis, offset_ticks| Price { axis, offset_ticks };
        let x = information(vec![0.5, 198.0]);
        assert_eq!(price(1, -2).at(&x).unwrap(), 196);
        assert!(price(0, 0).at(&x).is_err(), "not an integer tick");
        assert!(price(2, 0).at(&x).is_err(), "absent coordinate");
        assert!(price(1, -198).at(&x).is_err(), "nonpositive");
        assert!(price(1, i64::MAX).at(&x).is_err(), "overflow");
        assert!(price(0, 0).at(&information(vec![f64::NAN])).is_err());
        assert!(price(0, 0).at(&information(vec![1e300])).is_err());
    }

    /// A one-mode program with bound BestBid and MarkPrice axes, a post
    /// intervention and one joint wealth fill for it.
    fn program() -> Program {
        let mut program: Program = serde_json::from_str(include_str!(
            "../../../../examples/observed-local-model.json"
        ))
        .unwrap();
        program.binding.features = vec![Feature::BestBid, Feature::MarkPrice];
        let reset = program.modes[0].flows[0].observations[0].reset.clone();
        let wealth = program.modes[0].flows[0].wealth_rate[0].clone();
        program.modes[0]
            .interventions
            .push(super::super::belief_qvi::InterventionSpec {
                id: "post".into(),
                plan: Plan::default(),
                reset,
                wealth,
            });
        program.joint_wealth = vec![super::super::compile::JointWealthAttachment {
            mode: 0,
            flow: "keep".into(),
            label: "public_batch".into(),
            wealth: super::super::wealth::LinearWealth {
                tick_lot_value: 1.0,
                mark_axis: 2,
                inventory: vec![vec![0, 1]],
            },
            paths: vec![super::super::compile::LocalPath {
                source: 0,
                destination: 1,
                weight: program.modes[0].flows[0].wealth_rate[0].clone(),
                fills: vec![super::super::wealth::FillLeg {
                    liquidity: None,
                    price_axis: Some(1),
                    fee_rate: None,
                    side: 1,
                    lots: 1,
                    price_ticks: -1.0,
                    fee: 0.0,
                }],
                settled_cash: 0.0,
            }],
        }];
        program
    }
    fn link() -> WealthLink {
        WealthLink {
            mode: 0,
            flow: "keep".into(),
            label: "public_batch".into(),
            path: 0,
            fill: 0,
        }
    }
    fn post_template(side: i8, axis: usize, offset_ticks: i64, lots: i64) -> Template {
        Template {
            mode: 0,
            action_id: "post".into(),
            commands: vec![TemplateCommand {
                action: TemplateAction::Post {
                    side,
                    price: Price { axis, offset_ticks },
                    lots,
                },
                wealth_links: vec![link()],
            }],
        }
    }
    fn with(templates: Vec<Template>) -> Execution {
        Execution {
            maximum_slots: 1,
            templates,
            catalog: None,
        }
    }
    #[test]
    fn validate_binds_every_economic_template_to_its_wealth_fill() {
        let program = program();
        with(vec![post_template(1, 1, -1, 1)])
            .validate(&program)
            .unwrap();
        let refused = |execution: Execution| execution.validate(&program).unwrap_err();
        // No finite domain.
        assert!(refused(Execution::default()).contains("finite"));
        // Duplicate template.
        assert!(refused(with(vec![post_template(1, 1, -1, 1); 2])).contains("duplicate"));
        // Absent action.
        let mut absent = post_template(1, 1, -1, 1);
        absent.action_id = "missing".into();
        assert!(refused(with(vec![absent])).contains("absent"));
        // The fill must agree on side, lots and price.
        for (side, axis, offset, lots) in [(-1, 1, -1, 1), (1, 1, -1, 2), (1, 1, 0, 1)] {
            assert!(
                refused(with(vec![post_template(side, axis, offset, lots)])).contains("disagree")
            );
        }
        // The price binds an authoritative tick coordinate.
        assert!(refused(with(vec![post_template(1, 2, -1, 1)])).contains("authoritative"));
        // An economic command needs its fill; a cancel may not invent one.
        let mut bare = post_template(1, 1, -1, 1);
        bare.commands[0].wealth_links.clear();
        assert!(refused(with(vec![bare])).contains("self-financing"));
        let cancel = |index, links| Template {
            mode: 0,
            action_id: "post".into(),
            commands: vec![TemplateCommand {
                action: TemplateAction::Cancel {
                    slot: Slot { side: 1, index },
                },
                wealth_links: links,
            }],
        };
        assert!(refused(with(vec![cancel(0, vec![link()])])).contains("invent"));
        assert!(refused(with(vec![cancel(1, vec![])])).contains("cancel slot"));
        // The action must not also keep an absolute plan.
        let mut absolute = program.clone();
        absolute.modes[0].interventions[0].plan = Plan {
            commands: vec![super::super::control::Command {
                id: 1,
                after_ack: vec![],
                action: post(1),
            }],
        };
        assert!(
            with(vec![post_template(1, 1, -1, 1)])
                .validate(&absolute)
                .unwrap_err()
                .contains("absolute")
        );
    }
    #[test]
    fn an_amend_template_names_a_slot_inside_the_domain() {
        let program = program();
        let amend = |index| Template {
            mode: 0,
            action_id: "post".into(),
            commands: vec![TemplateCommand {
                action: TemplateAction::Amend {
                    slot: Slot { side: 1, index },
                    price: Price {
                        axis: 1,
                        offset_ticks: -1,
                    },
                    total_lots: 1,
                },
                wealth_links: vec![link()],
            }],
        };
        with(vec![amend(0)]).validate(&program).unwrap();
        let refused = with(vec![amend(1)]).validate(&program).unwrap_err();
        assert!(refused.contains("slot"), "{refused}");
    }
    #[test]
    fn signature_ignores_identities_and_prices_and_bounds_active_slots() {
        use crate::orders::Pending;
        let execution = with(vec![]);
        let features = features();
        let mut a = state();
        a.orders.insert(1, order(1, 2, 0, Pending::None));
        let mut b = state();
        let mut other = order(1, 2, 0, Pending::None);
        other.price = 5;
        other.generation = 7;
        b.orders.insert(9, other);
        assert_eq!(
            execution.signature(&a, &features).unwrap(),
            execution.signature(&b, &features).unwrap()
        );
        // Filled quantity, pending command and inventory are the mode.
        let mut c = a.clone();
        c.orders.get_mut(&1).unwrap().order.fill(5, 1).unwrap();
        assert_ne!(
            execution.signature(&a, &features).unwrap(),
            execution.signature(&c, &features).unwrap()
        );
        let mut d = a.clone();
        d.ledger.position = 1;
        assert_ne!(
            execution.signature(&a, &features).unwrap(),
            execution.signature(&d, &features).unwrap()
        );
        // Unless inventory is a bound feature.
        let mut with_inventory = features.clone();
        with_inventory.push(Feature::Inventory);
        assert_eq!(
            execution.signature(&a, &with_inventory).unwrap(),
            execution.signature(&d, &with_inventory).unwrap()
        );
        // Every active slot needs its price coordinate; slots are bounded.
        assert!(execution.signature(&a, &[]).is_err());
        a.orders.insert(2, order(-1, 2, 0, Pending::None));
        assert!(execution.signature(&a, &features).is_err());
    }
    #[test]
    fn instantiate_fills_fresh_identities_and_live_slots() {
        use crate::orders::Pending;
        let posting = post_template(1, 1, -1, 1);
        let cancel = Template {
            mode: 0,
            action_id: "cancel".into(),
            commands: vec![TemplateCommand {
                action: TemplateAction::Cancel {
                    slot: Slot { side: 1, index: 0 },
                },
                wealth_links: vec![],
            }],
        };
        let execution = with(vec![posting, cancel.clone()]);
        let x = information(vec![0.5, 198.0, 201.0]);
        let mut s = state();
        s.commands
            .insert(4, intent(post(1), CommandStatus::Confirmed));
        let mut done = order(1, 1, 1, Pending::None);
        done.order.close_if_filled();
        s.orders.insert(6, done);
        let plan = execution
            .instantiate(0, "post", &x, &s, &[], 0)
            .unwrap()
            .unwrap();
        assert_eq!(plan.commands.len(), 1);
        assert_eq!(plan.commands[0].id, 5);
        assert!(matches!(
            plan.commands[0].action,
            Action::Post {
                key: OrderKey {
                    id: 7,
                    generation: 1
                },
                side: 1,
                price: 197,
                lots: 1,
            }
        ));
        // Unknown actions have no template.
        assert!(
            execution
                .instantiate(0, "keep", &x, &s, &[], 0)
                .unwrap()
                .is_none()
        );
        assert!(
            execution
                .instantiate(1, "post", &x, &s, &[], 0)
                .unwrap()
                .is_none()
        );
        // A full domain refuses another post.
        let mut live = order(1, 1, 0, Pending::None);
        live.generation = 3;
        s.orders.insert(8, live);
        assert!(execution.instantiate(0, "post", &x, &s, &[], 0).is_err());
        // A cancel targets the slot's order at its generation.
        let plan = execution
            .instantiate(0, "cancel", &x, &s, &[], 0)
            .unwrap()
            .unwrap();
        assert!(matches!(
            plan.commands[0].action,
            Action::Cancel {
                key: OrderKey {
                    id: 8,
                    generation: 3
                }
            }
        ));
        // Two commands on one slot are refused.
        let mut twice = cancel.clone();
        twice.commands.push(twice.commands[0].clone());
        let execution = Execution {
            maximum_slots: 2,
            templates: vec![twice],
            catalog: None,
        };
        assert!(execution.instantiate(0, "cancel", &x, &s, &[], 0).is_err());
        // No active order: the slot is absent.
        assert!(
            with(vec![cancel])
                .instantiate(0, "cancel", &x, &state(), &[], 0)
                .is_err()
        );
    }
}
