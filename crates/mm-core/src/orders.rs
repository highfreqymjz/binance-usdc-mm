//! Command uncertainty is separate from exchange order facts.
use crate::Result;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Pending {
    None,
    Place,
    Cancel,
    Amend { new_total: i64 },
    UnknownPlace,
    UnknownCancel,
    UnknownAmend { new_total: i64 },
}
/// Most orders finish with zero or one execution. Keep those identities inline.
/// The serialized map and iteration order are identical for all sizes.
#[derive(Debug, Clone, PartialEq, Default)]
enum OrderTrades {
    #[default]
    Empty,
    Single(u64, i64),
    Multiple(imbl::OrdMap<u64, i64>),
    Settled(std::sync::Arc<[(u64, i64)]>),
}

impl OrderTrades {
    fn get(&self, id: u64) -> Option<i64> {
        match self {
            Self::Empty => None,
            Self::Single(key, qty) => (*key == id).then_some(*qty),
            Self::Multiple(map) => map.get(&id).copied(),
            Self::Settled(rows) => rows.binary_search_by_key(&id, |row| row.0)
                .ok().map(|index| rows[index].1),
        }
    }

    fn iter(&self) -> impl Iterator<Item = (u64, i64)> + '_ {
        let single = match self {
            Self::Single(id, qty) => Some((*id, *qty)),
            _ => None,
        };
        let many = match self {
            Self::Multiple(map) => Some(map.iter()),
            _ => None,
        };
        let settled = match self {
            Self::Settled(rows) => &rows[..],
            _ => &[],
        };
        single.into_iter().chain(many.into_iter().flatten().map(|(&id, &qty)| (id, qty)))
            .chain(settled.iter().copied())
    }

    fn insert(&mut self, id: u64, qty: i64) {
        match self {
            Self::Empty => *self = Self::Single(id, qty),
            Self::Single(prior, quantity) => {
                let map = [(*prior, *quantity), (id, qty)].into_iter().collect();
                *self = Self::Multiple(map);
            }
            Self::Multiple(map) => { map.insert(id, qty); }
            Self::Settled(rows) => {
                let mut map: imbl::OrdMap<_, _> = rows.iter().copied().collect();
                map.insert(id, qty);
                *self = Self::Multiple(map);
            }
        }
    }
}

impl Serialize for OrderTrades {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter())
    }
}

impl<'de> Deserialize<'de> for OrderTrades {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let map = imbl::OrdMap::<u64, i64>::deserialize(deserializer)?;
        Ok(match map.len() {
            0 => Self::Empty,
            1 => {
                let (&id, &qty) = map.iter().next().ok_or_else(|| serde::de::Error::custom("missing execution"))?;
                Self::Single(id, qty)
            }
            _ => Self::Multiple(map),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "StoredOrder")]
pub struct Order {
    pub side: i64,
    pub total: i64,
    pub filled: i64,
    pub terminal: bool,
    pub pending: Pending,
    // Shared by successive Core cuts. A late or duplicate fill does not copy
    // the complete execution history of the order.
    trades: OrderTrades,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredOrder {
    side: i64,
    total: i64,
    filled: i64,
    terminal: bool,
    pending: Pending,
    trades: OrderTrades,
}

impl TryFrom<StoredOrder> for Order {
    type Error = String;

    fn try_from(stored: StoredOrder) -> Result<Self> {
        let mut order = Self {
            side: stored.side,
            total: stored.total,
            filled: stored.filled,
            terminal: stored.terminal,
            pending: stored.pending,
            trades: stored.trades,
        };
        if ![-1, 1].contains(&order.side) || order.total <= 0
            || !(0..=order.possible_total()).contains(&order.filled)
            || matches!(order.pending, Pending::Amend { new_total } | Pending::UnknownAmend { new_total } if new_total <= 0)
        {
            return Err("invalid recovered order quantity, side or amendment".into());
        }
        let booked = order.trades.iter().try_fold(0_i64, |sum, (_, qty)| {
            if qty <= 0 { return Err("nonpositive recovered execution quantity"); }
            sum.checked_add(qty).ok_or("recovered order execution quantity overflow")
        })?;
        if booked != order.filled {
            return Err("recovered executions disagree with cumulative order quantity".into());
        }
        order.compact_settled_trades();
        Ok(order)
    }
}
impl Order {
    fn compact_settled_trades(&mut self) {
        if self.terminal && self.pending == Pending::None
            && let OrderTrades::Multiple(map) = &self.trades
        {
            self.trades = OrderTrades::Settled(map.iter().map(|(&id, &qty)| (id, qty)).collect());
        }
    }
    pub fn new(side: i64, total: i64) -> Result<Self> {
        if ![-1, 1].contains(&side) || total <= 0 {
            return Err("invalid order".into());
        }
        Ok(Self {
            side,
            total,
            filled: 0,
            terminal: false,
            pending: Pending::Place,
            trades: OrderTrades::Empty,
        })
    }
    /// Whether this order already recorded the given execution identity.
    pub fn has_trade(&self, id: u64) -> bool {
        self.trade_quantity(id).is_some()
    }
    pub(crate) fn trade_quantity(&self, id: u64) -> Option<i64> {
        self.trades.get(id)
    }
    pub fn trades(&self) -> impl Iterator<Item = (u64, i64)> + '_ {
        self.trades.iter()
    }

    pub fn fill(&mut self, id: u64, qty: i64) -> Result<i64> {
        if let Some(old) = self.trades.get(id) {
            return if old == qty {
                Ok(0)
            } else {
                Err("conflicting trade identity".into())
            };
        }
        // Historical repeats are idempotent, but a new execution cannot
        // consume the cancelled remainder of a settled order.
        if self.terminal {
            return Err("new execution contradicts settled terminal quantity".into());
        }
        if qty <= 0 {
            return Err("invalid fill".into());
        }
        let n = self.filled.checked_add(qty).ok_or("fill overflow")?;
        if n > self.possible_total() {
            return Err("fill exceeds reachable quantity".into());
        }
        self.trades.insert(id, qty);
        self.filled = n;
        Ok(qty * self.side)
    }
    /// Nothing can execute beyond the largest reachable total, so executions
    /// that reach it close the order themselves; no receipt follows a resting
    /// order that is simply filled. A pending command still needs its own
    /// evidence and keeps `pending` until then.
    pub fn close_if_filled(&mut self) {
        if self.filled == self.possible_total() {
            self.terminal = true;
        }
        self.compact_settled_trades();
    }
    fn possible_total(&self) -> i64 {
        match self.pending {
            Pending::Amend { new_total } | Pending::UnknownAmend { new_total } => {
                self.total.max(new_total)
            }
            _ => self.total,
        }
    }
    pub fn remaining_bound(&self) -> i64 {
        if self.terminal {
            0
        } else {
            self.possible_total() - self.filled
        }
    }
    pub fn begin(&mut self, p: Pending) -> Result<()> {
        if self.pending != Pending::None || self.terminal {
            return Err("order command already pending or terminal".into());
        }
        match p {
            Pending::Cancel => {}
            Pending::Amend { new_total } if new_total > self.filled => {}
            _ => return Err("invalid command transition".into()),
        }
        self.pending = p;
        Ok(())
    }
    /// A definitive rejection resolves the command, not necessarily the order.
    /// In particular a rejected cancel leaves all remaining quantity live.
    pub fn reject_command(&mut self) -> Result<()> {
        match self.pending {
            Pending::Place | Pending::UnknownPlace => {
                if self.filled != 0 {
                    return Err("rejected placement conflicts with confirmed executions".into());
                }
                self.terminal = true;
            }
            Pending::Cancel | Pending::UnknownCancel => {}
            Pending::Amend { .. } | Pending::UnknownAmend { .. } => {
                if self.filled > self.total {
                    return Err("rejected amendment conflicts with confirmed executions".into());
                }
            }
            Pending::None => return Err("no pending command to reject".into()),
        }
        self.pending = Pending::None;
        // Executions may have reached the surviving total while it was pending.
        self.close_if_filled();
        Ok(())
    }
    pub fn timeout(&mut self) {
        self.pending = match self.pending {
            Pending::Place => Pending::UnknownPlace,
            Pending::Cancel => Pending::UnknownCancel,
            Pending::Amend { new_total } => Pending::UnknownAmend { new_total },
            x => x,
        }
    }
    pub fn reconcile(&mut self, total: i64, filled: i64, terminal: bool) -> Result<()> {
        // Only the outstanding amendment can change the venue total.
        // Cancellation of an amendment leaves the prior total in force.
        if total != self.total && !matches!(self.pending,
            Pending::Amend { new_total } | Pending::UnknownAmend { new_total } if total == new_total)
        {
            return Err("order total differs from both current and requested quantity".into());
        }
        if (self.terminal && !terminal)
            || (!terminal && filled == total)
            || total < filled
            || filled < self.filled
            || filled < 0
            || total <= 0
        {
            return Err("inconsistent order evidence".into());
        }
        // Missing individual executions must be reconciled before accepting a cumulative jump.
        if filled != self.filled {
            return Err("missing execution records".into());
        }
        self.total = total;
        self.terminal = terminal;
        self.pending = Pending::None;
        self.compact_settled_trades();
        Ok(())
    }
}
pub fn exposure(position: i64, orders: &[Order]) -> Result<(i64, i64)> {
    exposure_of(position, orders)
}
/// Same reachable-exposure bound over any order iterator, so callers need not clone orders.
pub fn exposure_of<'a>(
    position: i64,
    orders: impl IntoIterator<Item = &'a Order>,
) -> Result<(i64, i64)> {
    let (mut lo, mut hi) = (position, position);
    for o in orders {
        let n = o.remaining_bound();
        if o.side > 0 {
            hi = hi.checked_add(n).ok_or("exposure overflow")?
        } else {
            lo = lo.checked_sub(n).ok_or("exposure overflow")?
        }
    }
    Ok((lo, hi))
}
