//! Command uncertainty is separate from exchange order facts.
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Order {
    pub side: i64,
    pub total: i64,
    pub filled: i64,
    pub terminal: bool,
    pub pending: Pending,
    trades: BTreeMap<u64, i64>,
}
impl Order {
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
            trades: BTreeMap::new(),
        })
    }
    /// Whether this order already recorded the given execution identity.
    pub fn has_trade(&self, id: u64) -> bool {
        self.trades.contains_key(&id)
    }
    pub fn trades_in(&self, first: u64, last: u64) -> impl Iterator<Item = (u64, i64)> + '_ {
        self.trades.range(first..=last).map(|(&id, &quantity)| (id, quantity))
    }

    pub fn fill(&mut self, id: u64, qty: i64) -> Result<i64> {
        if let Some(old) = self.trades.get(&id) {
            return if *old == qty {
                Ok(0)
            } else {
                Err("conflicting trade identity".into())
            };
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
        if (self.terminal && !terminal)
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
