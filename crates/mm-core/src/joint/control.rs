//! Shared order intents, delivered observations and physical execution semantics.
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Action {
    Post {
        key: OrderKey,
        side: i8,
        price: i64,
        lots: i64,
    },
    Cancel {
        key: OrderKey,
    },
    /// Exchange total quantity includes previous fills; amendment loses priority.
    Amend {
        key: OrderKey,
        new_generation: u64,
        price: i64,
        total_lots: i64,
    },
    Reduce {
        side: i8,
        lots: i64,
        limit: Option<i64>,
    },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Command {
    pub id: u64,
    pub after_ack: Vec<u64>,
    pub action: Action,
}
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Plan {
    pub commands: Vec<Command>,
}
impl Plan {
    pub fn validate(&self) -> Result<()> {
        self.validate_after(&BTreeSet::new())
    }

    /// The plan's command order is a DAG over `prior` (identities already
    /// known) and its own earlier commands, with no duplicate identity or
    /// dependency. Read in place (a plan is a few commands): allocates
    /// nothing, for the live decision's legal domain (`State::check_live_plan`).
    pub(crate) fn validate_after(&self, prior: &BTreeSet<u64>) -> Result<()> {
        for (at, c) in self.commands.iter().enumerate() {
            let earlier = &self.commands[..at];
            let seen = |id: u64| prior.contains(&id) || earlier.iter().any(|command| command.id == id);
            if !c.after_ack.iter().all(|&id| seen(id))
                || c.after_ack.iter().enumerate().any(|(i, id)| c.after_ack[..i].contains(id))
                || seen(c.id)
            {
                return Err("command DAG is cyclic, unordered or duplicates ids".into());
            }
            match &c.action {
                Action::Post {
                    side, price, lots, ..
                } => {
                    if ![-1, 1].contains(side) || *price <= 0 || *lots <= 0 {
                        return Err("invalid post".into());
                    }
                }
                Action::Amend {
                    key,
                    new_generation,
                    price,
                    total_lots,
                } => {
                    if *new_generation <= key.generation || *price <= 0 || *total_lots <= 0 {
                        return Err("invalid amendment".into());
                    }
                }
                Action::Reduce { side, lots, limit } => {
                    if ![-1, 1].contains(side) || *lots <= 0 || limit.is_some_and(|p| p <= 0) {
                        return Err("invalid reduce action".into());
                    }
                }
                Action::Cancel { .. } => {}
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OrderKey {
    pub id: u64,
    pub generation: u64,
}
