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
    /// Price-time order of a side's own orders (review of #132 P0-C): the
    /// price is that of the side's own live order at this slot index plus
    /// the offset (instead of the book's best), so a later order of the side
    /// can only be placed behind an earlier one and identity order is price
    /// order. On a QuoteEdge axis the order's edge is then the slot's edge
    /// plus the shift (a coupled reset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind_slot: Option<usize>,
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
        if let Some(index) = self.behind_slot {
            let (_, order) = Slot { side, index }.order(state)?;
            if order.price % tick != 0 {
                return Err("template price: anchor order off the tick grid".into());
            }
            let price = (order.price / tick)
                .checked_add(self.offset_ticks)
                .ok_or("template price overflow")?;
            // Never ahead of the anchor (a higher bid, a lower ask); 0 is
            // the anchor's own price (an amend of that order).
            if (side > 0 && self.offset_ticks > 0) || (side < 0 && self.offset_ticks < 0) {
                return Err("an order anchored to a slot may not be ahead of it".into());
            }
            if price <= 0 {
                return Err("nonpositive instantiated template price".into());
            }
            return Ok(price);
        }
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
    /// Order totals a template may post, in lots.
    pub order_lots: Vec<i64>,
    pub minimum_inventory_lots: i64,
    pub maximum_inventory_lots: i64,
    /// Calibrated reachable execution states; avoids materializing the
    /// full Cartesian product of every layer and command status.
    pub structured_modes: Vec<CatalogState>,
    /// Allowed spacings (ticks) of a side's later orders behind the
    /// previous one (A1–D2 review, B1). Empty: spacing is not part of the
    /// mode (every `gap_ticks` 0; a release then fixes it elsewhere).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<i64>,
}
/// Kind of an unresolved command in an execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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
/// Pending command of an active order in an execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SideState {
    Empty,
    /// No active order, and an unresolved command whose order already
    /// completed (filled before its receipt).
    Orphan(CommandKind, CommandStatus),
    Order {
        total_lots: i64,
        filled_lots: i64,
        pending: OrderPending,
        #[serde(default)]
        reduce_only: bool,
        /// Ticks this order sits behind the side's previous own order (0
        /// for the side's first). A1–D2 review, B1: with a catalog
        /// spacing set (`Catalog::gaps`) every later order's spacing is
        /// part of the execution state, so a side's ladder is any vector
        /// (d_1, …, d_{L−1}) of allowed spacings, not one fixed step.
        #[serde(default, skip_serializing_if = "is_zero")]
        gap_ticks: i64,
    },
}
fn is_zero(x: &i64) -> bool {
    *x == 0
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogState {
    pub inventory_lots: i64,
    pub sides: Vec<(i8, SideState)>,
}
impl SideState {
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
                gap_ticks,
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
                if *gap_ticks == 0 {
                    format!("{filled_lots}/{total_lots}-{role}-{pending}")
                } else {
                    format!("{filled_lots}/{total_lots}-{role}-{pending}@{gap_ticks}")
                }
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
    gaps: &[(i64, usize, i64)],
) -> Result<String> {
    pending.sort_by_key(|(category, side, status)| format!("{category}{side}{status:?}"));
    // Spacings enter only when some order has one, so the signatures of
    // catalogs without spacing (and of releases built before) are unchanged.
    if gaps.iter().all(|(_, _, g)| *g == 0) {
        super::controller::fingerprint(&(inventory, slots, pending))
    } else {
        super::controller::fingerprint(&(inventory, slots, pending, gaps))
    }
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
            // An amend or a reduce-only place whose order filled before the
            // command's receipt.
            SideState::Orphan(CommandKind::Amend, Prepared),
            SideState::Orphan(CommandKind::Amend, Attempted),
            SideState::Orphan(CommandKind::Reduce, Attempted),
        ];
        for &total_lots in &self.order_lots {
            states.push(SideState::Order {
                total_lots,
                filled_lots: 0,
                pending: OrderPending::Place(Prepared),
                reduce_only: false,
                gap_ticks: 0,
            });
            // A protective reduce-only order: prepared, then like a place.
            states.push(SideState::Order {
                total_lots,
                filled_lots: 0,
                pending: OrderPending::Reduce(Prepared),
                reduce_only: true,
                gap_ticks: 0,
            });
            for filled_lots in 0..total_lots {
                for (pending, reduce_only) in [
                    (OrderPending::Place(Attempted), false),
                    (OrderPending::Resting, false),
                    (OrderPending::Cancel(CommandStatus::Waiting), false),
                    (OrderPending::Cancel(Prepared), false),
                    (OrderPending::Cancel(Attempted), false),
                    (OrderPending::Reduce(Attempted), true),
                    (OrderPending::Resting, true),
                    (OrderPending::Cancel(CommandStatus::Waiting), true),
                    (OrderPending::Cancel(Prepared), true),
                    (OrderPending::Cancel(Attempted), true),
                ] {
                    states.push(SideState::Order {
                        total_lots,
                        filled_lots,
                        pending,
                        reduce_only,
                        gap_ticks: 0,
                    });
                }
                // An amend of the order's quantity to another catalog size
                // above its fills.
                for &new_total_lots in &self.order_lots {
                    if new_total_lots == total_lots || new_total_lots <= filled_lots {
                        continue;
                    }
                    for status in [Prepared, Attempted] {
                        states.push(SideState::Order {
                            total_lots,
                            filled_lots,
                            pending: OrderPending::Amend {
                                status,
                                new_total_lots,
                            },
                            reduce_only: false,
                            gap_ticks: 0,
                        });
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
            || self.gaps.iter().any(|g| *g <= 0 || *g > 1_000)
            || {
                let mut g = self.gaps.clone();
                g.sort_unstable();
                g.dedup();
                g.len() != self.gaps.len()
            }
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
        let mut gaps = Vec::new();
        for (side, state) in &ordered {
            if let Some((kind, status)) = state.command() {
                pending.push((kind.name(), *side, status));
            }
            if let SideState::Order {
                total_lots,
                filled_lots,
                pending: p,
                reduce_only,
                gap_ticks,
            } = state
            {
                gaps.push((i64::from(*side), *ranks.get(side).unwrap_or(&0), *gap_ticks));
                // Active orders are ranked by their relative order identity;
                // empty catalog positions do not create gaps in that rank.
                let rank = ranks.entry(*side).or_default();
                let slot_rank = *rank;
                *rank += 1;
                let p = match p {
                    OrderPending::Resting => crate::orders::Pending::None,
                    OrderPending::Place(_) | OrderPending::Reduce(_) => {
                        crate::orders::Pending::Place
                    }
                    OrderPending::Cancel(CommandStatus::Waiting) => crate::orders::Pending::None,
                    OrderPending::Cancel(_) => crate::orders::Pending::Cancel,
                    OrderPending::Amend {
                        status: CommandStatus::Waiting,
                        ..
                    } => crate::orders::Pending::None,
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
        encode(Some(atoms(inventory_lots)?), &slots, pending, &gaps)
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
    ) -> Result<Option<usize>> {
        if sides.len() != self.sides.len() {
            return Err("catalog slot count mismatch".into());
        }
        let sides = self.canonical_slots(sides);
        let signature = self.signature(lot, inventory_lots, &sides)?;
        Ok(modes.iter().position(|mode| mode.signature == signature))
    }
    /// The structured modes reachable under the sequential execution
    /// policy: on each side at most one command is in flight at a time
    /// (a post, cancel, amend or reduce is sent only when no other command
    /// of that side is unresolved), and no state whose reachable inventory
    /// (current inventory plus every remaining bid, minus every remaining
    /// ask) leaves `[minimum_inventory_lots, maximum_inventory_lots]`.
    ///
    /// This is a restriction of the policy class, not an approximation of
    /// the dynamics: the release's interventions must enforce it (no new
    /// command on a side with one unresolved), and the value is optimal
    /// only within that class (final design §7.4: a candidate-set
    /// optimum, the scope gap to concurrent-command policies is reported as
    /// unknown). Empty and orphan slots of one side are exchangeable
    /// (`canonical_slots`), live orders are not: they are ranked, so every
    /// distinct ordering of a side's live order states is a mode. The count
    /// grows with levels as ordered (non-command states)^k times the command
    /// states, instead of every slot's full state set to the power k.
    pub fn sequential_modes(&self) -> Result<Vec<CatalogState>> {
        self.validate()?;
        let states = self.side_states();
        let quiet: Vec<SideState> = states
            .iter()
            .copied()
            .filter(|state| state.command().is_none())
            .collect();
        let busy: Vec<SideState> = states
            .iter()
            .copied()
            .filter(|state| state.command().is_some())
            .collect();
        // Multisets of `k` quiet states (indices nondecreasing), each with
        // optionally one busy state in place of one quiet slot.
        fn multisets(n: usize, k: usize) -> Vec<Vec<usize>> {
            let mut out = Vec::new();
            let mut current = Vec::with_capacity(k);
            fn walk(
                n: usize,
                k: usize,
                from: usize,
                cur: &mut Vec<usize>,
                out: &mut Vec<Vec<usize>>,
            ) {
                if cur.len() == k {
                    out.push(cur.clone());
                    return;
                }
                for i in from..n {
                    cur.push(i);
                    walk(n, k, i, cur, out);
                    cur.pop();
                }
            }
            walk(n, k, 0, &mut current, &mut out);
            out
        }
        // Every order of the side's live orders: the engine ranks a side's
        // orders by their relative identity (`signature`), so two live
        // orders in different states at swapped ranks are different modes
        // (a partial fill at rank 0 or at rank 1; their price axes differ).
        // Non-order slots carry no rank; duplicate orderings are removed by
        // the signature below.
        fn orderings(set: &[SideState]) -> Vec<Vec<SideState>> {
            let orders: Vec<SideState> = set
                .iter()
                .copied()
                .filter(|s| matches!(s, SideState::Order { .. }))
                .collect();
            let others: Vec<SideState> = set
                .iter()
                .copied()
                .filter(|s| !matches!(s, SideState::Order { .. }))
                .collect();
            fn permute(
                rest: &mut Vec<SideState>,
                cur: &mut Vec<SideState>,
                out: &mut Vec<Vec<SideState>>,
            ) {
                if rest.is_empty() {
                    out.push(cur.clone());
                    return;
                }
                for i in 0..rest.len() {
                    if rest[..i].contains(&rest[i]) {
                        continue;
                    }
                    let state = rest.remove(i);
                    cur.push(state);
                    permute(rest, cur, out);
                    cur.pop();
                    rest.insert(i, state);
                }
            }
            let mut out = Vec::new();
            permute(&mut orders.clone(), &mut Vec::new(), &mut out);
            for ordering in &mut out {
                ordering.extend(others.iter().copied());
            }
            out
        }
        // Every allowed spacing of each later live order (rank ≥ 1) of a
        // side's ordering; the first keeps 0 (B1).
        let gaps = self.gaps.clone();
        let spaced = move |set: Vec<SideState>| -> Vec<Vec<SideState>> {
            let mut out = vec![set];
            if gaps.is_empty() {
                return out;
            }
            let ranks: Vec<usize> = out[0]
                .iter()
                .enumerate()
                .filter(|(_, s)| matches!(s, SideState::Order { .. }))
                .map(|(i, _)| i)
                .skip(1)
                .collect();
            for i in ranks {
                out = out
                    .into_iter()
                    .flat_map(|set| {
                        gaps.iter()
                            .map(|g| {
                                let mut next = set.clone();
                                if let SideState::Order { gap_ticks, .. } = &mut next[i] {
                                    *gap_ticks = *g;
                                }
                                next
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect();
            }
            out
        };
        let side_sets_plain = |k: usize| -> Vec<Vec<SideState>> {
            let mut sets = Vec::new();
            if k == 0 {
                sets.push(Vec::new());
                return sets;
            }
            for chosen in multisets(quiet.len(), k) {
                let set: Vec<SideState> = chosen.iter().map(|&i| quiet[i]).collect();
                sets.extend(orderings(&set));
            }
            for chosen in multisets(quiet.len(), k - 1) {
                for state in &busy {
                    let mut set: Vec<SideState> = chosen.iter().map(|&i| quiet[i]).collect();
                    set.push(*state);
                    sets.extend(orderings(&set));
                }
            }
            sets
        };
        let side_sets = |k: usize| -> Vec<Vec<SideState>> {
            let sets = side_sets_plain(k);
            sets.into_iter().flat_map(&spaced).collect()
        };
        // A post held before it is prepared becomes an order of up to the
        // largest catalog size: its reachable inventory counts that order,
        // so preparing it never leaves the catalog.
        let largest = self.order_lots.iter().copied().max().unwrap_or(0);
        let remaining = |state: &SideState| -> i64 {
            match state {
                // A pending amend may take effect: the larger quantity.
                SideState::Order {
                    total_lots,
                    filled_lots,
                    pending: OrderPending::Amend { new_total_lots, .. },
                    ..
                } => (*total_lots).max(*new_total_lots) - filled_lots,
                SideState::Order {
                    total_lots,
                    filled_lots,
                    ..
                } => total_lots - filled_lots,
                SideState::Orphan(CommandKind::Post, CommandStatus::Waiting) => largest,
                _ => 0,
            }
        };
        let bids = self.sides.iter().filter(|s| **s == 1).count();
        let asks = self.sides.iter().filter(|s| **s == -1).count();
        let mut modes = Vec::new();
        // Distinct slot assignments the engine cannot tell apart (a resting
        // order with a waiting cancel on another slot of its side, and the
        // order whose own cancel is waiting) are one mode: the first kept.
        // The signature's equalities do not
        // depend on the lot size.
        let mut seen = std::collections::BTreeSet::new();
        for inventory in self.minimum_inventory_lots..=self.maximum_inventory_lots {
            for bid in side_sets(bids) {
                let high = bid.iter().map(remaining).sum::<i64>() + inventory;
                if high > self.maximum_inventory_lots {
                    continue;
                }
                for ask in side_sets(asks) {
                    let low = inventory - ask.iter().map(remaining).sum::<i64>();
                    if low < self.minimum_inventory_lots {
                        continue;
                    }
                    let (mut bid_iter, mut ask_iter) = (bid.iter(), ask.iter());
                    let sides = self
                        .sides
                        .iter()
                        .map(|side| {
                            let state = if *side == 1 {
                                bid_iter.next()
                            } else {
                                ask_iter.next()
                            };
                            state
                                .map(|state| (*side, *state))
                                .ok_or("sequential catalog slot count mismatch")
                        })
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    let sides = self.canonical_slots(&sides);
                    if seen.insert(self.signature(1, inventory, &sides)?) {
                        modes.push(CatalogState {
                            inventory_lots: inventory,
                            sides,
                        });
                    }
                }
            }
        }
        Ok(modes)
    }
    /// Every mode of the catalog, in its canonical order (inventory, then
    /// side states in catalog order). Two states with the same signature
    /// (an orphan command on either side) are one mode, the first kept.
    pub fn modes(&self, lot: i64) -> Result<Vec<CatalogMode>> {
        self.validate()?;
        if lot <= 0 {
            return Err("invalid catalog lot".into());
        }
        if !self.structured_modes.is_empty() {
            let mut modes = Vec::with_capacity(self.structured_modes.len());
            let mut seen = std::collections::BTreeSet::new();
            for declared in &self.structured_modes {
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
                                        || *filled_lots >= *total_lots
                                        || !self.order_lots.contains(new_total_lots)
                                        || *new_total_lots <= *filled_lots
                                )
                                || matches!(
                                    state,
                                    SideState::Order {
                                        total_lots,
                                        filled_lots,
                                        ..
                                    } if !self.order_lots.contains(total_lots)
                                        || *filled_lots < 0
                                        || *filled_lots >= *total_lots
                                )
                        })
                {
                    return Err("invalid structured execution catalog mode".into());
                }
                let sides = self.canonical_slots(&declared.sides);
                let signature = self.signature(lot, declared.inventory_lots, &sides)?;
                if !seen.insert(signature.clone()) {
                    return Err("duplicate structured execution catalog mode".into());
                }
                modes.push(CatalogMode {
                    name: Self::name(declared.inventory_lots, &sides),
                    signature,
                    inventory_lots: declared.inventory_lots,
                    sides,
                });
            }
            return Ok(modes);
        }
        Err("execution catalog requires explicit reachable structured_modes".into())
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
                TemplateAction::Post { side, lots, price } => {
                    // B1: a post behind the side's previous own order sits
                    // the template's offset behind it (side-relative).
                    let gap_ticks = if self.gaps.is_empty() || price.behind_slot.is_none() {
                        0
                    } else {
                        let gap = -i64::from(*side) * price.offset_ticks;
                        if !self.gaps.contains(&gap) {
                            return Err("post spacing outside the execution catalog".into());
                        }
                        gap
                    };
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
                        reduce_only: false,
                        gap_ticks,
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
                            gap_ticks,
                        } => {
                            *state = SideState::Order {
                                total_lots: *total_lots,
                                filled_lots: *filled_lots,
                                pending: OrderPending::Cancel(CommandStatus::Prepared),
                                reduce_only: *reduce_only,
                                gap_ticks: *gap_ticks,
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
                    let (old_total, filled, reduce_only, gap_ticks) = match sides[target].1 {
                        SideState::Order {
                            total_lots,
                            filled_lots,
                            pending: OrderPending::Resting,
                            reduce_only,
                            gap_ticks,
                        } if total_lots > filled_lots && total_lots >= 0 => {
                            (total_lots, filled_lots, reduce_only, gap_ticks)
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
                            *total_lots - filled,
                            |sum, (index, (_, other))| match other {
                                SideState::Order {
                                    total_lots,
                                    filled_lots,
                                    ..
                                } if index != target => {
                                    sum.checked_add(total_lots - filled_lots).ok_or_else(|| {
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
                        gap_ticks,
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
                        gap_ticks: 0,
                    };
                }
            }
        }
        Ok((mode.inventory_lots, sides))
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

fn command_known_terminal(state: &State, command: &crate::engine::Intent) -> bool {
    let key = match &command.command.action {
        Action::Post { key, .. } | Action::Cancel { key } | Action::Amend { key, .. } => {
            Some(key.clone())
        }
        Action::Reduce { .. } => state.orders.get(&command.command.id).map(|order| OrderKey {
            id: command.command.id,
            generation: order.generation,
        }),
    };
    key.is_some_and(|key| {
        state
            .terminal_reports
            .get(&key.id)
            .is_some_and(|report| report.order == key)
    })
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
        || price.behind_slot.is_some()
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
                    let reduce = matches!(command.action, TemplateAction::Reduce { .. });
                    if ![-1, 1].contains(&side)
                        || lots <= 0
                        || !reduce && command.wealth_links.is_empty()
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
                        let valid = match price.behind_slot {
                            // From the book's best: the axis keeps its value
                            // and moves by the offset.
                            None => {
                                reset.scale.get(price.axis) == Some(&1.0)
                                    && reset.shift.get(price.axis) == Some(&expected)
                                    && !coupled
                            }
                            // Behind the side's own order at `index`: the
                            // order's edge is that order's edge plus the
                            // offset's shift (scale 0, unit coupling).
                            // A ladder (no axis for the anchor's rank): the
                            // order is priced from the side's one axis, which
                            // keeps its value; its fills book the axis plus
                            // its rank's ladder offset (checked below).
                            Some(_)
                                if program
                                    .action_support
                                    .as_ref()
                                    .is_some_and(|m| m.ladder_ticks.is_some()) =>
                            {
                                let ladder = program
                                    .action_support
                                    .as_ref()
                                    .and_then(|m| m.ladder_ticks)
                                    .filter(|l| *l > 0);
                                ladder.is_some_and(|l| {
                                    (price.offset_ticks == 0
                                        || price.offset_ticks == -i64::from(side) * l)
                                        && reset.scale.get(price.axis) == Some(&1.0)
                                        && reset.shift.get(price.axis) == Some(&0.0)
                                        && !coupled
                                })
                            }
                            Some(index) => {
                                let anchor = program.binding.features.iter().position(|f| {
                                    matches!(f, Feature::QuoteEdge { side: s, rank } if *s == side && *rank == index)
                                });
                                let anchor = anchor.map(|i| i + program.hidden_states - 1);
                                reset.scale.get(price.axis) == Some(&0.0)
                                    && reset.shift.get(price.axis) == Some(&expected)
                                    && anchor.is_some_and(|a| {
                                        row.is_some_and(|row| {
                                            row.iter()
                                                .enumerate()
                                                .all(|(j, v)| *v == if j == a { 1.0 } else { 0.0 })
                                        })
                                    })
                            }
                        };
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
                            // The fill books the order's own edge: the axis,
                            // plus its ladder rank's offset for a ladder order.
                            let expected_offset = match (
                                price.behind_slot,
                                program.action_support.as_ref().and_then(|m| m.ladder_ticks),
                            ) {
                                (Some(index), Some(l)) => {
                                    let rank = index as i64 + i64::from(price.offset_ticks != 0);
                                    rank * l
                                }
                                _ => 0,
                            };
                            if fill.side != side
                                || fill.lots != lots
                                || fill.edge_axis != price.axis
                                || fill.edge_offset_ticks != expected_offset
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
            .filter(|(id, o)| !o.order.terminal && !known_terminal(state, **id, o))
            .collect();
        if active.len() > self.maximum_slots {
            return Err("active execution slots outside released domain".into());
        }
        // Slot rank is deterministic within side. Economic prices/inventory must
        // bind continuous coordinates, so administrative ids do not multiply modes.
        let mut slots: Vec<SlotKey> = Vec::new();
        // A1–D2 review, B1: with a spacing catalog the ticks each later
        // order of a side sits behind the previous one are part of the mode.
        let spaced = self.catalog.as_ref().is_some_and(|c| !c.gaps.is_empty());
        let tick = state.config.contract.units().tick;
        let mut gaps = Vec::new();
        for side in [-1, 1] {
            let mut previous: Option<i64> = None;
            for (rank, (_, o)) in active
                .iter()
                .filter(|(_, o)| o.order.side == side)
                .enumerate()
            {
                let gap = match previous {
                    Some(before) if spaced => {
                        let behind = side * (before - o.price);
                        if tick <= 0 || behind % tick != 0 {
                            return Err("own order spacing off the tick grid".into());
                        }
                        behind / tick
                    }
                    _ => 0,
                };
                previous = Some(o.price);
                gaps.push((side, rank, gap));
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
        let mut pending = Vec::new();
        for c in state.commands.values().filter(|c| {
            !command_known_terminal(state, c)
                && !matches!(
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
        encode(inventory, &slots, pending, &gaps)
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
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/binance-core-config.json"
        ))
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
            decision_certificate: None,
            command: super::super::control::Command {
                id: 0,
                after_ack: vec![],
                action,
            },
            attempted_ns: matches!(
                status,
                CommandStatus::Attempted
                    | CommandStatus::Unknown
                    | CommandStatus::Confirmed
                    | CommandStatus::Rejected
                    | CommandStatus::Reconciled
            )
            .then_some(0),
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
        let mut catalog = Catalog {
            sides,
            order_lots: vec![2],
            minimum_inventory_lots: -2,
            maximum_inventory_lots: 2,
            structured_modes: vec![],
            gaps: vec![],
        };
        catalog.structured_modes = catalog.sequential_modes().unwrap();
        Execution {
            maximum_slots: catalog.sides.len(),
            templates: vec![],
            catalog: Some(catalog),
        }
    }

    #[test]
    fn catalog_requires_explicit_reachable_states() {
        let mut catalog = execution(vec![1, -1]).catalog.unwrap();
        let mut encoded = serde_json::to_value(&catalog).unwrap();
        encoded.as_object_mut().unwrap().remove("structured_modes");
        assert!(serde_json::from_value::<Catalog>(encoded).is_err());
        catalog.structured_modes.clear();
        assert_eq!(
            catalog.modes(1).unwrap_err(),
            "execution catalog requires explicit reachable structured_modes"
        );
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
        assert_eq!(lookup(&s).1, "inv1|bid:1/2-maker-resting|ask:empty");
        // An ask placed and sent, with its post command attempted.
        s.orders.insert(43, order(-1, 2, 0, Pending::Place));
        s.commands
            .insert(4, intent(post(-1), CommandStatus::Attempted));
        assert_eq!(
            lookup(&s).1,
            "inv1|bid:1/2-maker-resting|ask:0/2-maker-place-attempted"
        );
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
            "inv1|bid:1/2-maker-cancel-prepared|ask:0/2-maker-place-attempted"
        );
        // The bid completes while its cancel is still pending: an orphan.
        let bid = s.orders.get_mut(&42).unwrap();
        bid.order.fill(2, 1).unwrap();
        bid.order.close_if_filled();
        s.ledger.position = 2;
        assert_eq!(
            lookup(&s).1,
            "inv2|bid:done+cancel-prepared|ask:0/2-maker-place-attempted"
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
        let price = |axis, offset_ticks| Price {
            axis,
            offset_ticks,
            behind_slot: None,
        };
        let x = information(vec![0.5, 198.0]);
        assert_eq!(price(1, -2).at(&x).unwrap(), 196);
        assert!(price(0, 0).at(&x).is_err(), "not an integer tick");
        assert!(price(2, 0).at(&x).is_err(), "absent coordinate");
        assert!(price(1, -198).at(&x).is_err(), "nonpositive");
        assert!(price(1, i64::MAX).at(&x).is_err(), "overflow");
        assert!(price(0, 0).at(&information(vec![f64::NAN])).is_err());
        assert!(price(0, 0).at(&information(vec![1e300])).is_err());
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
                    price: Price {
                        axis,
                        offset_ticks,
                        behind_slot: None,
                    },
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

impl Execution {
    /// Canonical order keys in the exact catalog slot order. Accounted fills
    /// and terminal orders are not invented from a physical posterior.
    pub fn joint_order_bindings(
        &self,
        state: &State,
        features: &[Feature],
    ) -> Result<Vec<Option<super::belief_qvi::JointOrderBinding>>> {
        let catalog = self
            .catalog
            .as_ref()
            .ok_or("joint order binding requires execution catalog")?;
        let (mode, _) = self
            .catalog_mode(state, features)?
            .ok_or("joint canonical catalog mode missing")?;
        let modes = catalog.modes(state.config.contract.units().lot)?;
        let mut result = vec![None; modes[mode].sides.len()];
        for side in [-1i8, 1] {
            let orders: Vec<_> = state
                .orders
                .iter()
                .filter(|(id, o)| {
                    !o.order.terminal
                        && !known_terminal(state, **id, o)
                        && o.order.side == i64::from(side)
                })
                .collect();
            let slots: Vec<_> = modes[mode]
                .sides
                .iter()
                .enumerate()
                .filter(|(_, (s, o))| *s == side && matches!(o, SideState::Order { .. }))
                .map(|(slot, _)| slot)
                .collect();
            if orders.len() != slots.len() {
                return Err("canonical joint slot cardinality mismatch".into());
            }
            for ((id, order), slot) in orders.into_iter().zip(slots) {
                result[slot] = Some(super::belief_qvi::JointOrderBinding {
                    key: super::belief_qvi::JointOrderIdentity::Canonical(OrderKey {
                        id: *id,
                        generation: order.generation,
                    }),
                    side,
                    price_atoms: Some(order.price),
                });
            }
            let orphan_slots: Vec<_> = modes[mode]
                .sides
                .iter()
                .enumerate()
                .filter_map(|(slot, (s, state))| {
                    if *s == side && matches!(state, SideState::Orphan(CommandKind::Reduce, _)) {
                        Some(slot)
                    } else {
                        None
                    }
                })
                .collect();
            let orphan_orders: Vec<_> = state
                .commands
                .values()
                .filter(|intent| {
                    matches!(intent.command.action, Action::Reduce { side: s, .. } if s == side)
                        && !command_known_terminal(state, intent)
                        && !matches!(
                            intent.status,
                            CommandStatus::Confirmed
                                | CommandStatus::Rejected
                                | CommandStatus::Abandoned
                        )
                })
                .filter_map(|intent| {
                    state
                        .orders
                        .get(&intent.command.id)
                        .filter(|order| order.order.terminal)
                        .map(|order| (intent.command.id, order))
                })
                .collect();
            if orphan_orders.len() != orphan_slots.len() {
                return Err("unresolved IOC terminal identity and catalog differ".into());
            }
            for ((id, order), slot) in orphan_orders.into_iter().zip(orphan_slots) {
                result[slot] = Some(super::belief_qvi::JointOrderBinding {
                    key: super::belief_qvi::JointOrderIdentity::Canonical(OrderKey {
                        id,
                        generation: order.generation,
                    }),
                    side,
                    price_atoms: Some(order.price),
                });
            }
        }
        Ok(result)
    }
    /// Bind newly prepared orders after a common action. Existing physical
    /// bindings, including unreported partial fills, survive unchanged.
    pub fn bind_joint_orders(
        &self,
        state: &State,
        features: &[Feature],
        posterior: &mut super::belief_qvi::JointPosterior,
    ) -> Result<()> {
        let canonical = self.joint_order_bindings(state, features)?;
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
        posterior.known_order_keys = canonical.clone();
        let catalog = self
            .catalog
            .as_ref()
            .ok_or("joint order binding requires catalog")?;
        let modes = catalog.modes(state.config.contract.units().lot)?;
        for branch in &mut posterior.branches {
            let mode = modes
                .get(branch.state.mode)
                .ok_or("unknown physical catalog mode")?;
            if branch.order_keys.len() != mode.sides.len() {
                return Err("physical binding and catalog slot mismatch".into());
            }
            for side in [-1i8, 1] {
                let slots: Vec<_> = mode
                    .sides
                    .iter()
                    .enumerate()
                    .filter(|(_, (s, o))| *s == side && matches!(o, SideState::Order { .. }))
                    .map(|(slot, _)| slot)
                    .collect();
                let existing: Vec<_> = branch
                    .order_keys
                    .iter()
                    .flatten()
                    .filter(|o| o.side == side)
                    .cloned()
                    .collect();
                let candidates: Vec<_> = canonical
                    .iter()
                    .flatten()
                    .filter(|o| {
                        o.side == side
                            && !existing.iter().any(|e| e.key == o.key)
                            && !branch.pending.iter().any(|p| {
                                p.fills.iter().any(|f| f.order.key == o.key)
                                    || p.completion.as_ref().is_some_and(|c| c.order.key == o.key)
                            })
                    })
                    .cloned()
                    .collect();
                let mut unused = candidates.into_iter();
                for slot in slots {
                    if branch.order_keys[slot].as_ref().is_none_or(|o| {
                        matches!(o.key, super::belief_qvi::JointOrderIdentity::Planned { .. })
                    }) {
                        branch.order_keys[slot] =
                            Some(unused.next().ok_or(
                                "new physical order lacks authoritative prepared binding",
                            )?);
                    }
                }
            }
        }
        Ok(())
    }
}
