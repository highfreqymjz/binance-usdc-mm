//! Policy-conditional, observable event-boundary contract (design §§30–32).
//! No queue truth, credentials or execution authorizations cross this interface.
use super::{latency::Censor, numeric::Random};
use serde::{Deserialize, Serialize};
use trading_types::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Absent,
    PendingNew,
    Live,
    Partial,
    CancelPending,
    Filled,
    Canceled,
    Rejected,
    Unknown,
}
impl Status {
    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::Absent | Self::Filled | Self::Canceled | Self::Rejected
        )
    }
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Wait,
    Keep,
    Post { side: i8, price: i64, lots: i64 },
    Cancel,
    Exit,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub symbol: String,
    pub time: f64,
    pub status: Status,
    pub side: i8,
    pub order_price: i64,
    pub order_lots: i64,
    pub remaining: i64,
    pub cumulative: i64,
    pub inventory: i64,
    /// Self-financing cash in settlement currency; not a futures wallet.
    pub cash: f64,
    pub mark_price: f64,
    /// Net executable inventory valuation (includes exit fees), settlement units.
    pub close_value: f64,
    pub order_age: f64,
    pub pending_commands: u32,
    pub unresolved_cash: bool,
    /// Locally delivered, pre-decision features only.
    pub features: Vec<f64>,
}
impl State {
    pub fn validate(&self) -> Result<()> {
        if self.symbol.is_empty()
            || [
                self.time,
                self.cash,
                self.mark_price,
                self.close_value,
                self.order_age,
            ]
            .iter()
            .any(|x| !x.is_finite())
            || (self.inventory == 0 && self.close_value != 0.0)
            || self.mark_price <= 0.0
            || self.order_age < 0.0
            || self.order_lots < 0
            || self.remaining < 0
            || self.cumulative < 0
            || self.cumulative > self.order_lots
            || self.remaining > self.order_lots - self.cumulative
            || self.features.iter().any(|x| !x.is_finite())
            || self.inventory == i64::MIN
            || (self.status != Status::Absent
                && (![-1, 1].contains(&self.side) || self.order_price <= 0 || self.order_lots == 0))
            || (self.status.terminal() && self.remaining != 0)
            || (self.status == Status::Absent && (self.order_lots != 0 || self.cumulative != 0))
            || (matches!(
                self.status,
                Status::PendingNew
                    | Status::Live
                    | Status::Partial
                    | Status::CancelPending
                    | Status::Unknown
            ) && self.remaining != self.order_lots - self.cumulative)
            || (self.status == Status::Filled && self.cumulative != self.order_lots)
            || (self.status == Status::Rejected && self.cumulative != 0)
            || (self.status == Status::Live && self.cumulative != 0)
            || (self.status == Status::Partial && (self.cumulative == 0 || self.remaining == 0))
        {
            return Err("invalid observable order/account state".into());
        }
        Ok(())
    }
    pub fn resolved(&self) -> bool {
        self.status.terminal()
            && self.inventory == 0
            && self.pending_commands == 0
            && !self.unresolved_cash
    }
    pub fn wealth(&self, unit: f64) -> f64 {
        self.cash + self.inventory as f64 * self.mark_price * unit
    }
    pub fn check_action(&self, action: &Action) -> Result<()> {
        self.validate()?;
        let valid = match action {
            Action::Wait | Action::Keep => true,
            Action::Post { side, price, lots } => {
                self.status == Status::Absent
                    && self.pending_commands == 0
                    && [-1, 1].contains(side)
                    && *price > 0
                    && *lots > 0
            }
            Action::Cancel => {
                matches!(
                    self.status,
                    Status::Live | Status::Partial | Status::Unknown
                ) && self.pending_commands == 0
                    && self.remaining > 0
            }
            Action::Exit => {
                self.status.terminal() && self.pending_commands == 0 && self.inventory != 0
            }
        };
        if valid {
            Ok(())
        } else {
            Err("action incompatible with observable state".into())
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Key {
    pub status: Status,
    pub side: i8,
    pub order_price: i64,
    pub order_lots: i64,
    pub remaining: i64,
    pub cumulative: i64,
    pub inventory: i64,
    pub pending_commands: u32,
    pub unresolved_cash: bool,
    pub action: Action,
}
impl Key {
    pub fn new(s: &State, a: &Action) -> Self {
        Self {
            status: s.status,
            side: s.side,
            order_price: s.order_price,
            order_lots: s.order_lots,
            remaining: s.remaining,
            cumulative: s.cumulative,
            inventory: s.inventory,
            pending_commands: s.pending_commands,
            unresolved_cash: s.unresolved_cash,
            action: a.clone(),
        }
    }
}
/// A JOINT mark. A price change does not end an order, nor does a partial fill.
/// Cash derives from actual prices/quantities/fees exactly once. No extra markout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mark {
    pub status: Status,
    pub fill_lots: i64,
    pub fill_price: f64,
    pub fee: f64,
    pub exit_lots: i64,
    pub exit_price: f64,
    pub exit_fee: f64,
    /// Funding/fee correction/etc. supplied by the same economic ledger.
    pub other_cash: f64,
    pub mark_price: f64,
    pub close_value: f64,
    pub features: Vec<f64>,
    pub pending_commands: u32,
    pub unresolved_cash: bool,
    pub reason: String,
}
impl Mark {
    pub fn apply(&self, before: &State, action: &Action, dt: f64, unit: f64) -> Result<State> {
        before.check_action(action)?;
        if !dt.is_finite()
            || dt <= 0.0
            || !unit.is_finite()
            || unit <= 0.0
            || [
                self.fill_price,
                self.fee,
                self.exit_price,
                self.exit_fee,
                self.other_cash,
                self.mark_price,
                self.close_value,
            ]
            .iter()
            .any(|x| !x.is_finite())
            || self.fill_lots < 0
            || self.exit_lots < 0
            || self.reason.is_empty()
            || (self.fill_lots > 0 && self.fill_price <= 0.0)
            || (self.exit_lots > 0 && self.exit_price <= 0.0)
            || (self.fill_lots == 0 && self.fee != 0.0)
            || (self.exit_lots == 0 && self.exit_fee != 0.0)
            || (self.exit_lots > 0 && *action != Action::Exit)
            || self.features.len() != before.features.len()
        {
            return Err("invalid joint outcome mark".into());
        }
        let mut s = before.clone();
        let post = matches!(action, Action::Post { .. });
        if let Action::Post { side, price, lots } = action {
            s.side = *side;
            s.order_price = *price;
            s.order_lots = *lots;
            s.remaining = *lots;
            s.cumulative = 0;
        }
        if self.fill_lots > s.remaining
            || (before.status.terminal() && !post && self.fill_lots != 0)
        {
            return Err("fill exceeds live/unknown remaining quantity".into());
        }
        let allowed = match before.status {
            Status::Absent if post => matches!(
                self.status,
                Status::PendingNew
                    | Status::Live
                    | Status::Partial
                    | Status::Filled
                    | Status::Rejected
                    | Status::Unknown
            ),
            Status::Absent => self.status == Status::Absent,
            Status::PendingNew => matches!(
                self.status,
                Status::PendingNew
                    | Status::Live
                    | Status::Partial
                    | Status::Filled
                    | Status::Rejected
                    | Status::Unknown
            ),
            Status::Live | Status::Partial => {
                matches!(
                    self.status,
                    Status::Live
                        | Status::Partial
                        | Status::Filled
                        | Status::CancelPending
                        | Status::Unknown
                ) || (self.status == Status::Canceled && *action == Action::Cancel)
            }
            Status::CancelPending => matches!(
                self.status,
                Status::CancelPending | Status::Canceled | Status::Filled | Status::Unknown
            ),
            Status::Unknown => self.status != Status::Absent && self.status != Status::PendingNew,
            t => self.status == t,
        };
        if !allowed
            || (self.status == Status::CancelPending
                && before.status != Status::CancelPending
                && *action != Action::Cancel)
            || (*action == Action::Cancel
                && !matches!(
                    self.status,
                    Status::CancelPending | Status::Canceled | Status::Filled | Status::Unknown
                ))
        {
            return Err("illegal order lifecycle outcome".into());
        }
        s.cumulative = s
            .cumulative
            .checked_add(self.fill_lots)
            .ok_or("fill overflow")?;
        s.remaining -= self.fill_lots;
        s.inventory = s
            .inventory
            .checked_add(i64::from(s.side) * self.fill_lots)
            .ok_or("inventory overflow")?;
        s.cash -= f64::from(s.side) * self.fill_price * self.fill_lots as f64 * unit + self.fee;
        let exit_side = s.inventory.signum();
        if self.exit_lots > s.inventory.checked_abs().ok_or("inventory overflow")? {
            return Err("exit reverses inventory".into());
        }
        s.inventory = s
            .inventory
            .checked_sub(exit_side * self.exit_lots)
            .ok_or("inventory overflow")?;
        s.cash += exit_side as f64 * self.exit_price * self.exit_lots as f64 * unit - self.exit_fee
            + self.other_cash;
        s.status = self.status;
        if s.status.terminal() {
            s.remaining = 0;
        }
        s.time += dt;
        s.order_age = if post { dt } else { s.order_age + dt };
        s.mark_price = self.mark_price;
        s.close_value = self.close_value;
        s.features = self.features.clone();
        s.pending_commands = self.pending_commands;
        s.unresolved_cash = self.unresolved_cash;
        s.validate()?;
        Ok(s)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    pub state: State,
    pub action: Action,
    pub waiting: Censor,
    pub outcome: Option<Mark>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Episode {
    pub id: String,
    pub policy_version: String,
    pub rules_version: u64,
    pub fee_version: String,
    pub source_sha256: String,
    pub time_block: String,
    pub steps: Vec<Step>,
    pub final_state: State,
    pub censor_reason: Option<String>,
    pub gap: bool,
}
impl Episode {
    pub fn validate(&self, unit: f64) -> Result<()> {
        if self.id.is_empty()
            || self.policy_version.is_empty()
            || self.rules_version == 0
            || self.fee_version.is_empty()
            || self.time_block.is_empty()
            || self.source_sha256.len() != 64
            || !self.source_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || self.steps.is_empty()
        {
            return Err("incomplete episode provenance".into());
        }
        for (i, step) in self.steps.iter().enumerate() {
            step.state.check_action(&step.action)?;
            let after = self
                .steps
                .get(i + 1)
                .map(|s| &s.state)
                .unwrap_or(&self.final_state);
            match (&step.waiting, &step.outcome) {
                (Censor::Exact(dt), Some(mark)) => {
                    if &mark.apply(&step.state, &step.action, *dt, unit)? != after {
                        return Err("episode does not reconcile to economic ledger".into());
                    }
                }
                (Censor::Right(dt), None)
                    if i + 1 == self.steps.len()
                        && self.censor_reason.as_ref().is_some_and(|s| !s.is_empty()) =>
                {
                    let mut unchanged = step.state.clone();
                    unchanged.time += dt;
                    unchanged.order_age += dt;
                    if !dt.is_finite() || *dt <= 0.0 || &unchanged != after {
                        return Err("invalid right-censored episode".into());
                    }
                }
                _ => return Err(
                    "episode requires exact delivered boundaries or explicit final right censor"
                        .into(),
                ),
            }
        }
        self.final_state.validate()?;
        if !self.final_state.resolved() && self.censor_reason.is_none() {
            return Err("unresolved episode cannot be labeled complete".into());
        }
        Ok(())
    }
    pub fn start(&self) -> f64 {
        self.steps[0].state.time
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Boundary {
    pub elapsed: f64,
    pub mark: Mark,
}
pub trait Predictor {
    fn fingerprint(&self) -> String {
        self.version().to_owned()
    }
    fn rules_version(&self) -> Option<u64> {
        None
    }
    fn available_after(&self) -> f64 {
        f64::NEG_INFINITY
    }
    fn validate(&self) -> Result<()> {
        Ok(())
    }
    fn version(&self) -> &str;
    fn policy_version(&self) -> &str;
    fn unit(&self) -> f64;
    /// L_max: every `decision::rollout` path from `initial` that resolves by
    /// `resolution_end` under the operating cost `cost` has an objective of
    /// at least -L_max, whether it is drawn or not (a property of this
    /// model's marks, which `decision::rollout` checks on every drawn path). The
    /// hard stop and floor only bound drawn paths; a paired comparison
    /// charges the excess L_max - F of the undrawn ones
    /// (`connected::tail_adjusted_lower_bound`). None (the default): the
    /// model gives no such bound and no comparison certifies an improvement.
    fn worst_path_loss(&self, initial: &State, resolution_end: f64, cost: f64) -> Option<f64> {
        let _ = (initial, resolution_end, cost);
        None
    }
    /// age is survival since the previous event; time-dependent policies may
    /// interrupt at a local deadline. Conditional survival must not be reset.
    fn sample(
        &self,
        state: &State,
        action: &Action,
        age: f64,
        rng: &mut Random,
    ) -> Result<Boundary>;
}
