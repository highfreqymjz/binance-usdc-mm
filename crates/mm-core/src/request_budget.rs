//! Shared venue request accounting. Inputs are versioned capability costs and
//! bounded server accounting-time intervals, never strategy estimates.
//! No transport retries, credentials or runtime state mutations live here.
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
pub type Costs = BTreeMap<String, u64>;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limit {
    pub window_ms: u64,
    pub capacity: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeRange {
    pub lower_ms: u64,
    pub upper_ms: u64,
}
impl TimeRange {
    fn validate(self) -> Result<()> {
        if self.lower_ms > self.upper_ms {
            Err("inverted server time interval".into())
        } else {
            Ok(())
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Purpose {
    IncreaseRisk,
    Safety,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttemptState {
    Prepared,
    Attempted,
    Unknown,
    Resolved,
    Abandoned,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reservation {
    pub serial: u64,
    pub version: u64,
    pub purpose: Purpose,
    pub interval: TimeRange,
    pub costs: Costs,
    pub windows: BTreeMap<String, Vec<u64>>,
    pub state: AttemptState,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    pub observed: u64,
    pub attempted: u64,
    pub reserved: u64,
}
impl Usage {
    pub fn upper_bound(&self) -> Result<u64> {
        self.observed
            .checked_add(self.attempted)
            .and_then(|v| v.checked_add(self.reserved))
            .ok_or("request usage overflow".into())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CounterSnapshot {
    pub dimension: String,
    pub window_start_ms: u64,
    pub used: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenBucket {
    pub capacity: u64,
    pub refill_tokens: u64,
    pub refill_period_ms: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenState {
    pub credit_units: u128,
    pub updated_ms: u64,
}
/// Longest IP ban Binance documents for USDⓈ-M futures: "IP bans are
/// tracked and scale in duration for repeat offenders, from 2 minutes to 3
/// days." <https://developers.binance.com/docs/derivatives/usds-margined-futures/general-info>
pub const DOCUMENTED_MAXIMUM_BAN_MS: u64 = 3 * 24 * 3600 * 1000;
/// Cooldown of a rate-limited response that names no end (`Retry-After`).
///
/// A throttle (HTTP 429 / IP ban)
/// cools down until the longest budget window has passed plus `margin_ms`,
/// doubled for each throttle since the last success after a cooldown, at
/// most `maximum_ms`. An IP ban (HTTP 418) without `Retry-After` cools down
/// for `maximum_ms` at once. A `Retry-After` is always honoured as given: the
/// cooldown never ends before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ThrottlePolicy {
    pub margin_ms: u64,
    pub maximum_ms: u64,
}
impl Default for ThrottlePolicy {
    fn default() -> Self {
        Self {
            margin_ms: 5_000,
            maximum_ms: DOCUMENTED_MAXIMUM_BAN_MS,
        }
    }
}
/// Doublings stop here; the ceiling is reached long before.
const MAXIMUM_THROTTLE_DOUBLINGS: u32 = 32;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestBudget {
    #[serde(default)]
    pub token_buckets: BTreeMap<String, TokenBucket>,
    #[serde(default)]
    pub token_states: BTreeMap<String, TokenState>,
    pub version: u64,
    pub last_serial: u64,
    pub limits: BTreeMap<String, Limit>,
    pub protected: Costs,
    pub usage: BTreeMap<String, BTreeMap<u64, Usage>>,
    pub reservations: BTreeMap<String, Reservation>,
    pub latest_server_lower_ms: u64,
    pub blocked_until_ms: u64,
    /// Cooldown of a rate limit without `Retry-After` (`ThrottlePolicy`).
    #[serde(default)]
    pub throttle: ThrottlePolicy,
    /// Rate-limited responses since the last successful one after a cooldown.
    #[serde(default)]
    pub throttle_streak: u32,
    #[serde(skip_deserializing)]
    pub ready: bool,
    pub maximum_reservations: usize,
    pub maximum_windows: usize,
}
fn validate_limits(version: u64, limits: &BTreeMap<String, Limit>) -> Result<()> {
    if version == 0
        || limits.is_empty()
        || limits
            .iter()
            .any(|(k, l)| k.trim().is_empty() || l.window_ms == 0 || l.capacity == 0)
    {
        return Err("invalid versioned request limits".into());
    }
    Ok(())
}
impl RequestBudget {
    pub fn new(
        version: u64,
        limits: BTreeMap<String, Limit>,
        maximum_reservations: usize,
        maximum_windows: usize,
    ) -> Result<Self> {
        validate_limits(version, &limits)?;
        if maximum_reservations == 0 || maximum_windows == 0 {
            return Err("zero request accounting capacity".into());
        }
        Ok(Self {
            token_buckets: BTreeMap::new(),
            token_states: BTreeMap::new(),
            version,
            last_serial: 0,
            limits,
            protected: Costs::new(),
            usage: BTreeMap::new(),
            reservations: BTreeMap::new(),
            latest_server_lower_ms: 0,
            blocked_until_ms: 0,
            throttle: ThrottlePolicy::default(),
            throttle_streak: 0,
            ready: false,
            maximum_reservations,
            maximum_windows,
        })
    }
    fn validate_accounting(&self) -> Result<()> {
        validate_limits(self.version, &self.limits)?;
        self.validate_throttle()?;
        for (key, rule) in &self.token_buckets {
            if !self.limits.contains_key(key)
                || rule.capacity == 0
                || rule.refill_tokens == 0
                || rule.refill_period_ms == 0
            {
                return Err("invalid token bucket policy".into());
            }
            let cap = u128::from(rule.capacity) * u128::from(rule.refill_period_ms);
            if self
                .token_states
                .get(key)
                .is_some_and(|s| s.credit_units > cap)
            {
                return Err("invalid restored token credit".into());
            }
        }
        if self
            .token_states
            .keys()
            .any(|key| !self.token_buckets.contains_key(key))
        {
            return Err("orphan token state".into());
        }
        if self.maximum_reservations == 0
            || self.maximum_windows == 0
            || self.reservations.len() > self.maximum_reservations
        {
            return Err("invalid request accounting capacity".into());
        }
        if !self.protected.is_empty() {
            self.validate_costs(&self.protected)?;
        }
        let mut serials = std::collections::BTreeSet::new();
        let mut expected: BTreeMap<(String, u64), (u64, u64)> = BTreeMap::new();
        for (id, r) in &self.reservations {
            if id.is_empty()
                || id.len() > 128
                || r.serial == 0
                || r.serial > self.last_serial
                || !serials.insert(r.serial)
                || r.version == 0
                || r.version > self.version
                || r.windows.len() != r.costs.len()
            {
                return Err("invalid restored request identity/schema".into());
            }
            self.validate_costs(&r.costs)?;
            for (dimension, cost) in &r.costs {
                let starts = self.windows(dimension, r.interval)?;
                if r.windows.get(dimension) != Some(&starts) {
                    return Err("restored request windows differ from accounting domain".into());
                }
                for start in starts {
                    if start
                        .checked_add(self.limits[dimension].window_ms)
                        .is_some_and(|end| end <= self.latest_server_lower_ms)
                    {
                        continue;
                    }
                    let value = expected.entry((dimension.clone(), start)).or_default();
                    match r.state {
                        AttemptState::Prepared => {
                            value.0 = value
                                .0
                                .checked_add(*cost)
                                .ok_or("restored reservation overflow")?
                        }
                        AttemptState::Attempted
                        | AttemptState::Unknown
                        | AttemptState::Resolved => {
                            value.1 = value
                                .1
                                .checked_add(*cost)
                                .ok_or("restored attempt overflow")?
                        }
                        AttemptState::Abandoned => {}
                    }
                }
            }
        }
        for (dimension, windows) in &self.usage {
            let width = self
                .limits
                .get(dimension)
                .ok_or("unknown restored counter dimension")?
                .window_ms;
            for (start, usage) in windows {
                if start % width != 0 {
                    return Err("misaligned restored counter window".into());
                }
                let debit = expected
                    .remove(&(dimension.clone(), *start))
                    .unwrap_or_default();
                if (usage.reserved, usage.attempted) != debit {
                    return Err("restored request debit mismatch".into());
                }
            }
        }
        if expected.values().any(|v| *v != (0, 0)) {
            return Err("missing restored request debit bucket".into());
        }
        Ok(())
    }
    fn transact<T>(&mut self, action: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.validate_accounting()?;
        let mut next = self.clone();
        let result = action(&mut next)?;
        *self = next;
        Ok(result)
    }
    fn windows(&self, dimension: &str, time: TimeRange) -> Result<Vec<u64>> {
        time.validate()?;
        validate_limits(self.version, &self.limits)?;
        let limit = self
            .limits
            .get(dimension)
            .ok_or("unrecognized request dimension")?;
        let first = time.lower_ms / limit.window_ms;
        let last = time.upper_ms / limit.window_ms;
        let count = last
            .checked_sub(first)
            .and_then(|n| n.checked_add(1))
            .ok_or("window range overflow")?;
        if count > self.maximum_windows as u64 {
            return Err("time uncertainty exceeds accounting window capacity".into());
        }
        (first..=last)
            .map(|n| {
                n.checked_mul(limit.window_ms)
                    .ok_or("window start overflow".into())
            })
            .collect()
    }
    fn advance(&mut self, time: TimeRange) -> Result<()> {
        time.validate()?;
        if time.lower_ms < self.latest_server_lower_ms {
            return Err("server time lower-bound regression".into());
        }
        self.latest_server_lower_ms = time.lower_ms;
        for (key, state) in &mut self.token_states {
            let rule = self.token_buckets.get(key).ok_or("missing token policy")?;
            if time.lower_ms > state.updated_ms {
                let refill =
                    u128::from(time.lower_ms - state.updated_ms) * u128::from(rule.refill_tokens);
                let cap = u128::from(rule.capacity) * u128::from(rule.refill_period_ms);
                state.credit_units = state.credit_units.saturating_add(refill).min(cap);
                state.updated_ms = time.lower_ms;
            }
        }
        for (key, windows) in &mut self.usage {
            let width = self
                .limits
                .get(key)
                .ok_or("unknown retained rate dimension")?
                .window_ms;
            windows.retain(|start, _| {
                start
                    .checked_add(width)
                    .is_none_or(|end| end > time.lower_ms)
            });
        }
        Ok(())
    }
    fn validate_costs(&self, costs: &Costs) -> Result<()> {
        if costs.is_empty()
            || costs
                .iter()
                .any(|(key, cost)| *cost == 0 || !self.limits.contains_key(key))
        {
            return Err("empty/unknown/nonpositive request cost".into());
        }
        Ok(())
    }
    /// `protected` is the current recovery plan's concrete cost footprint, not a
    /// percentage. This is additional, unreserved contingency demand. Update
    /// it when the recovery plan changes; do not automatically subtract any
    /// arbitrary safety call from a different contingency. All calls share counters.
    pub fn protect(&mut self, costs: Costs) -> Result<()> {
        if !costs.is_empty() {
            self.validate_costs(&costs)?;
        }
        if costs
            .iter()
            .any(|(key, cost)| *cost > self.limits[key].capacity)
        {
            return Err("safety footprint exceeds venue limit".into());
        }
        self.protected = costs;
        Ok(())
    }
    /// Response counters do not automatically identify which local requests
    /// they include. Keep both terms as a conservative upper bound; do not
    /// subtract guessed overlap. This can bind capacity until the window ends.
    pub fn reconcile(&mut self, time: TimeRange, snapshots: &[CounterSnapshot]) -> Result<()> {
        self.transact(|next| {
            next.advance(time)?;
            let mut received = BTreeMap::new();
            for snapshot in snapshots {
                let limit = next
                    .limits
                    .get(&snapshot.dimension)
                    .ok_or("unknown counter dimension")?;
                if snapshot.window_start_ms % limit.window_ms != 0 {
                    return Err("misaligned counter window".into());
                }
                let key = (snapshot.dimension.clone(), snapshot.window_start_ms);
                if received.insert(key, snapshot.used).is_some() {
                    return Err("duplicate counter evidence".into());
                }
            }
            for dimension in next.limits.keys() {
                for start in next.windows(dimension, time)? {
                    let count = *received
                        .get(&(dimension.clone(), start))
                        .ok_or("incomplete current-window evidence")?;
                    let usage = next
                        .usage
                        .entry(dimension.clone())
                        .or_default()
                        .entry(start)
                        .or_default();
                    usage.observed = usage.observed.max(count);
                }
            }
            next.ready = true;
            Ok(())
        })
    }
    /// A typed exclusive-owner certificate differs from an observed API
    /// counter. Only entirely fresh windows after the quiet/drain boundary
    /// may be initialized; previous debits and observed counts are preserved.
    pub fn open_exclusive_windows(
        &mut self,
        time: TimeRange,
        exclusive_since_ms: u64,
    ) -> Result<()> {
        self.transact(|next| {
            if !next.ready {
                return Err("exclusive baseline requires completed conservative bootstrap".into());
            }
            next.advance(time)?;
            for (key, rule) in &next.token_buckets {
                next.token_states.entry(key.clone()).or_insert(TokenState {
                    credit_units: u128::from(rule.capacity) * u128::from(rule.refill_period_ms),
                    updated_ms: time.upper_ms,
                });
            }
            let dimensions: Vec<_> = next.limits.keys().cloned().collect();
            for dimension in dimensions {
                for start in next.windows(&dimension, time)? {
                    if start < exclusive_since_ms {
                        return Err("exclusive window predates quiet boundary".into());
                    }
                    next.usage
                        .entry(dimension.clone())
                        .or_default()
                        .entry(start)
                        .or_default();
                }
            }
            Ok(())
        })
    }
    /// New risk requires room for the whole independent protective plan,
    /// including dimensions the risk request itself does not consume (for
    /// example a zero-weight order still needs IP weight to cancel/reconcile).
    fn check_protected_headroom(&self, time: TimeRange) -> Result<()> {
        for (dimension, reserve) in &self.protected {
            if let Some(rule) = self.token_buckets.get(dimension) {
                let state = self
                    .token_states
                    .get(dimension)
                    .ok_or("token bucket baseline missing")?;
                let required = u128::from(*reserve) * u128::from(rule.refill_period_ms);
                if state.credit_units < required {
                    return Err("shared venue token capacity exceeded".into());
                }
            }
            for start in self.windows(dimension, time)? {
                let usage = self
                    .usage
                    .get(dimension)
                    .and_then(|windows| windows.get(&start))
                    .ok_or("missing server-counter baseline for possible request window")?;
                if usage
                    .upper_bound()?
                    .checked_add(*reserve)
                    .ok_or("protected request cost overflow")?
                    > self.limits[dimension].capacity
                {
                    return Err("shared venue request capacity exceeded".into());
                }
            }
        }
        Ok(())
    }
    /// Read-only: how many more risk-increasing reservations of `costs`
    /// the actual multi-window ledger (every possible server window, every
    /// token bucket, the protection reserve, the throttle) admits at `time`.
    /// Never refills beyond what the ledger proves; 0 when not ready.
    pub fn admissible_count(&self, costs: &Costs, time: TimeRange) -> Result<u64> {
        if !self.ready || costs.is_empty() {
            return Ok(0);
        }
        let mut next = self.clone();
        next.advance(time)?;
        if time.lower_ms < next.blocked_until_ms || next.check_protected_headroom(time).is_err() {
            return Ok(0);
        }
        let mut count = u64::MAX;
        for (key, cost) in costs {
            if *cost == 0 {
                continue;
            }
            let reserve = next.protected.get(key).copied().unwrap_or(0);
            if let Some(rule) = next.token_buckets.get(key) {
                let state = next
                    .token_states
                    .get(key)
                    .ok_or("token bucket baseline missing")?;
                let tokens = state.credit_units / u128::from(rule.refill_period_ms.max(1));
                let tokens = u64::try_from(tokens)
                    .unwrap_or(u64::MAX)
                    .saturating_sub(reserve);
                count = count.min(tokens / cost);
            }
            for start in next.windows(key, time)? {
                let Some(usage) = next.usage.get(key).and_then(|w| w.get(&start)) else {
                    return Ok(0);
                };
                let used = usage.upper_bound()?;
                let capacity = next
                    .limits
                    .get(key)
                    .ok_or("cost dimension without a limit")?
                    .capacity;
                count = count.min(capacity.saturating_sub(used).saturating_sub(reserve) / cost);
            }
        }
        Ok(if count == u64::MAX { 0 } else { count })
    }
    /// Read-only: whether the actual ledger admits, at `time`, every command
    /// of one decision in order, each with its own kind's cost vector and
    /// purpose (risk-increasing commands keep the protection reserve, safety
    /// commands may use it). The same `reserve` the Core's send path runs,
    /// on a clone; any refusal is "not admissible".
    pub fn admits_sequence(&self, commands: &[(&Costs, Purpose)], time: TimeRange) -> bool {
        let mut next = self.clone();
        let version = next.version;
        commands
            .iter()
            .enumerate()
            .all(|(index, (costs, purpose))| {
                next.reserve(
                    &format!("\u{0}admission-probe/{index}"),
                    version,
                    (*costs).clone(),
                    time,
                    *purpose,
                )
                .is_ok()
            })
    }
    pub fn reserve(
        &mut self,
        id: &str,
        version: u64,
        costs: Costs,
        time: TimeRange,
        purpose: Purpose,
    ) -> Result<u64> {
        self.reserve_with(id, version, costs, time, purpose, false)
    }
    /// `reserve`, for a frame on an already established WebSocket
    /// connection when `on_open_connection`: such a frame is not a request
    /// to the venue's REST API, whose limits and IP bans (HTTP 429/418) the
    /// throttle cooldown waits out, so the cooldown does not refuse it. Its
    /// costs are still charged and checked like any other.
    pub fn reserve_with(
        &mut self,
        id: &str,
        version: u64,
        costs: Costs,
        time: TimeRange,
        purpose: Purpose,
        on_open_connection: bool,
    ) -> Result<u64> {
        self.transact(|next| {
            if !next.ready || version != next.version {
                return Err("request budget not ready or stale version".into());
            }
            if id.is_empty()
                || id.len() > 128
                || next.reservations.contains_key(id)
                || next.reservations.len() >= next.maximum_reservations
            {
                return Err("request identity/capacity violation".into());
            }
            next.validate_costs(&costs)?;
            next.advance(time)?;
            if !on_open_connection && time.lower_ms < next.blocked_until_ms {
                return Err("venue throttle/ban cooldown active".into());
            }
            if purpose == Purpose::IncreaseRisk {
                next.check_protected_headroom(time)?;
            }
            for (key, cost) in &costs {
                if let Some(rule) = next.token_buckets.get(key) {
                    let state = next
                        .token_states
                        .get_mut(key)
                        .ok_or("token bucket baseline missing")?;
                    let protected = if purpose == Purpose::IncreaseRisk {
                        next.protected.get(key).copied().unwrap_or(0)
                    } else {
                        0
                    };
                    let required =
                        u128::from(cost.checked_add(protected).ok_or("token cost overflow")?)
                            * u128::from(rule.refill_period_ms);
                    if state.credit_units < required {
                        return Err("shared venue token capacity exceeded".into());
                    }
                    state.credit_units -= u128::from(*cost) * u128::from(rule.refill_period_ms);
                    // No refill credit is assumed until the latest possible
                    // server-accounting time of the pending operation passed.
                    state.updated_ms = state.updated_ms.max(time.upper_ms);
                }
            }
            let serial = next
                .last_serial
                .checked_add(1)
                .ok_or("request serial overflow")?;
            let mut windows = BTreeMap::new();
            // All dimensions are validated before the transaction commits.
            for (dimension, cost) in &costs {
                let starts = next.windows(dimension, time)?;
                for start in &starts {
                    let bucket = next
                        .usage
                        .get_mut(dimension)
                        .and_then(|windows| windows.get_mut(start))
                        .ok_or("missing server-counter baseline for possible request window")?;
                    let reserve = if purpose == Purpose::IncreaseRisk {
                        next.protected.get(dimension).copied().unwrap_or(0)
                    } else {
                        0
                    };
                    let required = bucket
                        .upper_bound()?
                        .checked_add(*cost)
                        .and_then(|n| n.checked_add(reserve))
                        .ok_or("request cost overflow")?;
                    if required > next.limits[dimension].capacity {
                        return Err("shared venue request capacity exceeded".into());
                    }
                    bucket.reserved = bucket
                        .reserved
                        .checked_add(*cost)
                        .ok_or("reservation overflow")?;
                }
                windows.insert(dimension.clone(), starts);
            }
            next.reservations.insert(
                id.into(),
                Reservation {
                    serial,
                    version,
                    purpose,
                    interval: time,
                    costs,
                    windows,
                    state: AttemptState::Prepared,
                },
            );
            next.last_serial = serial;
            Ok(serial)
        })
    }
    /// Call under the single writer before transport and persist the resulting
    /// attempt with the command. A crash thereafter must retain the debit.
    pub fn begin_attempt(
        &mut self,
        id: &str,
        version: u64,
        serial: u64,
        time: TimeRange,
    ) -> Result<()> {
        self.begin_attempt_with(id, version, serial, time, false)
    }
    /// `begin_attempt`; `on_open_connection` as for `reserve_with`.
    pub fn begin_attempt_with(
        &mut self,
        id: &str,
        version: u64,
        serial: u64,
        time: TimeRange,
        on_open_connection: bool,
    ) -> Result<()> {
        self.transact(|next| {
            if !next.ready || version != next.version {
                return Err("stale/unready request permit".into());
            }
            next.advance(time)?;
            if !on_open_connection && time.lower_ms < next.blocked_until_ms {
                return Err("venue throttle/ban cooldown active".into());
            }
            let reservation = next
                .reservations
                .get(id)
                .ok_or("missing request reservation")?
                .clone();
            if reservation.serial != serial
                || reservation.state != AttemptState::Prepared
                || reservation.version != version
                || time.lower_ms < reservation.interval.lower_ms
                || time.upper_ms > reservation.interval.upper_ms
            {
                return Err("attempt outside reserved generation/time domain".into());
            }
            if reservation.purpose == Purpose::IncreaseRisk {
                next.check_protected_headroom(time)?;
            }
            for (dimension, starts) in &reservation.windows {
                for start in starts {
                    if let Some(bucket) =
                        next.usage.get_mut(dimension).and_then(|w| w.get_mut(start))
                    {
                        let cost = reservation.costs[dimension];
                        bucket.reserved = bucket
                            .reserved
                            .checked_sub(cost)
                            .ok_or("reservation accounting underflow")?;
                        bucket.attempted = bucket
                            .attempted
                            .checked_add(cost)
                            .ok_or("attempt accounting overflow")?;
                        let protected = if reservation.purpose == Purpose::IncreaseRisk {
                            next.protected.get(dimension).copied().unwrap_or(0)
                        } else {
                            0
                        };
                        if bucket
                            .upper_bound()?
                            .checked_add(protected)
                            .ok_or("protected request cost overflow")?
                            > next.limits[dimension].capacity
                        {
                            return Err("updated counter exceeds remaining capacity".into());
                        }
                    }
                }
            }
            next.reservations
                .get_mut(id)
                .ok_or("missing request")?
                .state = AttemptState::Attempted;
            Ok(())
        })
    }
    pub fn abandon_unsent(&mut self, id: &str, serial: u64) -> Result<()> {
        self.transact(|next| {
            let reservation = next
                .reservations
                .get(id)
                .ok_or("missing request reservation")?
                .clone();
            if reservation.serial != serial || reservation.state != AttemptState::Prepared {
                return Err("cannot refund possibly sent request".into());
            }
            for (dimension, starts) in &reservation.windows {
                for start in starts {
                    if let Some(bucket) =
                        next.usage.get_mut(dimension).and_then(|w| w.get_mut(start))
                    {
                        bucket.reserved = bucket
                            .reserved
                            .checked_sub(reservation.costs[dimension])
                            .ok_or("reservation underflow")?;
                    }
                }
            }
            for (key, cost) in &reservation.costs {
                if let (Some(rule), Some(state)) =
                    (next.token_buckets.get(key), next.token_states.get_mut(key))
                {
                    let cap = u128::from(rule.capacity) * u128::from(rule.refill_period_ms);
                    state.credit_units = state
                        .credit_units
                        .saturating_add(u128::from(*cost) * u128::from(rule.refill_period_ms))
                        .min(cap);
                }
            }
            next.reservations
                .get_mut(id)
                .ok_or("missing request")?
                .state = AttemptState::Abandoned;
            Ok(())
        })
    }
    pub fn mark_unknown(&mut self, id: &str, serial: u64) -> Result<()> {
        self.validate_accounting()?;
        let request = self.reservations.get_mut(id).ok_or("missing request")?;
        if request.serial != serial
            || !matches!(
                request.state,
                AttemptState::Attempted | AttemptState::Unknown
            )
        {
            return Err("request was not attempted".into());
        }
        request.state = AttemptState::Unknown;
        Ok(())
    }
    /// Definitive response (success OR rejection) resolves transport ambiguity,
    /// not exchange order state, and does not refund consumed request capacity.
    pub fn resolve(&mut self, id: &str, serial: u64) -> Result<()> {
        self.validate_accounting()?;
        let request = self.reservations.get_mut(id).ok_or("missing request")?;
        if request.serial != serial
            || !matches!(
                request.state,
                AttemptState::Attempted | AttemptState::Unknown | AttemptState::Resolved
            )
        {
            return Err("unattempted response".into());
        }
        request.state = AttemptState::Resolved;
        Ok(())
    }
    /// Retire rate-request identities only after terminal transport state and
    /// every possible accounting window has ended. Unknowns stay retained.
    /// Persistent serials prevent late replies from targeting a reused name.
    pub fn retire_completed(&mut self, time: TimeRange) -> Result<usize> {
        self.transact(|next| {
            next.advance(time)?;
            let before = next.reservations.len();
            next.reservations.retain(|_, r| {
                !matches!(r.state, AttemptState::Resolved | AttemptState::Abandoned)
                    || r.windows.iter().any(|(key, starts)| {
                        starts.iter().any(|start| {
                            start
                                .checked_add(next.limits[key].window_ms)
                                .is_none_or(|end| end > time.lower_ms)
                        })
                    })
            });
            Ok(before - next.reservations.len())
        })
    }
    /// Service-only UNKNOWNs describe bounded reads/session timers, not orders.
    /// Once every possible accounting window ended their debit is historical;
    /// globally increasing service generations still reject late callbacks.
    pub fn retire_service_windows(&mut self, time: TimeRange) -> Result<()> {
        self.transact(|next| {
            next.advance(time)?;
            let expired: Vec<_> = next
                .reservations
                .iter()
                .filter(|(id, r)| {
                    id.starts_with("service/")
                        && r.windows.iter().all(|(key, starts)| {
                            starts.iter().all(|s| {
                                s.checked_add(next.limits[key].window_ms)
                                    .is_some_and(|end| end <= time.lower_ms)
                            })
                        })
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in expired {
                next.reservations.remove(&id);
            }
            Ok(())
        })
    }
    /// A venue usage counter reported on one response (Binance
    /// `X-MBX-USED-WEIGHT-1M`, `X-MBX-ORDER-COUNT-10S`, ...). It is the
    /// server's count for the window holding the response, somewhere in
    /// `time`: every window `time` touches is raised to at least `used`, a
    /// conservative upper bound that never lowers a debit. Windows already
    /// retired are left alone, and an older `time` than the latest seen is
    /// accepted: responses of concurrent requests arrive in any order.
    pub fn observe(&mut self, time: TimeRange, used: &BTreeMap<String, u64>) -> Result<()> {
        self.transact(|next| {
            for (dimension, count) in used {
                let width = next
                    .limits
                    .get(dimension)
                    .ok_or("unknown counter dimension")?
                    .window_ms;
                for start in next.windows(dimension, time)? {
                    if start
                        .checked_add(width)
                        .is_some_and(|end| end <= next.latest_server_lower_ms)
                    {
                        continue;
                    }
                    let usage = next
                        .usage
                        .entry(dimension.clone())
                        .or_default()
                        .entry(start)
                        .or_default();
                    usage.observed = usage.observed.max(*count);
                }
            }
            Ok(())
        })
    }
    pub fn cooldown(&mut self, until_server_ms: u64) {
        self.blocked_until_ms = self.blocked_until_ms.max(until_server_ms);
    }
    /// The cooldown policy must outlast the longest window it waits out.
    pub fn validate_throttle(&self) -> Result<()> {
        let longest = self.longest_window_ms();
        if self.throttle.margin_ms == 0
            || longest
                .checked_add(self.throttle.margin_ms)
                .is_none_or(|first| first > self.throttle.maximum_ms)
        {
            return Err(
                "invalid throttle policy: margin_ms must be positive and maximum_ms at least \
                 the longest budget window plus margin_ms"
                    .into(),
            );
        }
        Ok(())
    }
    fn longest_window_ms(&self) -> u64 {
        self.limits.values().map(|l| l.window_ms).max().unwrap_or(0)
    }
    /// The cooldown end `throttled` would set, without setting it.
    pub fn throttle_until(
        &self,
        upper_server_ms: u64,
        retry_after_ms: Option<u64>,
        ban: bool,
    ) -> Result<u64> {
        self.validate_throttle()?;
        let wait = match retry_after_ms {
            Some(ms) => ms,
            None if ban => self.throttle.maximum_ms,
            None => {
                let first = self.longest_window_ms() + self.throttle.margin_ms;
                let doublings = self.throttle_streak.min(MAXIMUM_THROTTLE_DOUBLINGS);
                first
                    .saturating_mul(1u64 << doublings)
                    .min(self.throttle.maximum_ms)
            }
        };
        Ok(upper_server_ms.saturating_add(wait))
    }
    /// A rate-limited response produced no later than `upper_server_ms`:
    /// nothing may be sent before the returned server time.
    pub fn throttled(
        &mut self,
        upper_server_ms: u64,
        retry_after_ms: Option<u64>,
        ban: bool,
    ) -> Result<u64> {
        let until = self.throttle_until(upper_server_ms, retry_after_ms, ban)?;
        self.cooldown(until);
        self.throttle_streak = self.throttle_streak.saturating_add(1);
        Ok(until)
    }
    /// A successful response produced no earlier than `lower_server_ms`,
    /// after the cooldown ended: the next throttle starts from the first step.
    pub fn throttle_settled(&mut self, lower_server_ms: u64) -> Result<()> {
        if self.throttle_streak == 0 || lower_server_ms < self.blocked_until_ms {
            return Err("no ended throttle cooldown to settle".into());
        }
        self.throttle_streak = 0;
        Ok(())
    }
    /// Operator release of a cooldown that ends at `blocked_until_ms`, as the
    /// operator read it: a stale or absent cooldown is refused.
    pub fn clear_cooldown(&mut self, blocked_until_ms: u64) -> Result<()> {
        if self.blocked_until_ms == 0 || self.blocked_until_ms != blocked_until_ms {
            return Err(format!(
                "the recorded cooldown ends at {} ms, not {blocked_until_ms}; nothing was cleared",
                self.blocked_until_ms
            ));
        }
        self.blocked_until_ms = 0;
        self.throttle_streak = 0;
        Ok(())
    }
    pub fn after_restart(&mut self) {
        self.ready = false;
        for r in self.reservations.values_mut() {
            if r.state == AttemptState::Attempted {
                r.state = AttemptState::Unknown;
            }
        }
    }
    pub fn reconfigure(&mut self, version: u64, limits: BTreeMap<String, Limit>) -> Result<()> {
        validate_limits(version, &limits)?;
        if version <= self.version
            || limits.len() != self.limits.len()
            || self.limits.iter().any(|(key, old)| {
                limits
                    .get(key)
                    .is_none_or(|new| new.window_ms != old.window_ms)
            })
        {
            return Err("nonmonotonic version or unsupported window-schema change".into());
        }
        self.version = version;
        self.limits = limits;
        self.ready = false;
        Ok(())
    }
}

/// Runtime-owned capability costs; callers cannot choose a cheaper send class.
/// Configuration is a local ceiling, not proof of current venue limits or
/// protection readiness. Before IncreaseRisk, the runtime must durably install
/// the concrete protective footprint with protect(), validate it against fresh
/// exchange facts, and keep it current when the policy or capability costs
/// change. Reserve and begin_attempt enforce every protected dimension, even
/// when the risk request consumes only a different counter dimension.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedRequests {
    pub budget: RequestBudget,
    pub command_costs: BTreeMap<String, Costs>,
}
impl ManagedRequests {
    pub fn new(
        version: u64,
        limits: BTreeMap<String, Limit>,
        command_costs: BTreeMap<String, Costs>,
        maximum_reservations: usize,
        maximum_windows: usize,
    ) -> Result<Self> {
        let budget = RequestBudget::new(version, limits, maximum_reservations, maximum_windows)?;
        for kind in ["place", "cancel", "amend", "reduce"] {
            let costs = command_costs
                .get(kind)
                .ok_or("missing command capability costs")?;
            if costs.is_empty()
                || costs
                    .iter()
                    .any(|(k, v)| !budget.limits.contains_key(k) || *v == 0)
            {
                return Err("invalid command capability costs".into());
            }
        }
        Ok(Self {
            budget,
            command_costs,
        })
    }
}

#[cfg(test)]
mod observe_tests {
    use super::*;
    fn budget() -> RequestBudget {
        let limits = BTreeMap::from([
            (
                "x-mbx-order-count-10s".to_owned(),
                Limit {
                    window_ms: 10_000,
                    capacity: 300,
                },
            ),
            (
                "x-mbx-used-weight-1m".to_owned(),
                Limit {
                    window_ms: 60_000,
                    capacity: 2400,
                },
            ),
        ]);
        RequestBudget::new(1, limits, 10, 10).unwrap()
    }
    fn used(name: &str, n: u64) -> BTreeMap<String, u64> {
        BTreeMap::from([(name.to_owned(), n)])
    }
    #[test]
    fn root_headroom_requires_a_baseline_in_every_possible_server_window() {
        let mut budget = budget();
        let current = TimeRange {
            lower_ms: 9_900,
            upper_ms: 9_900,
        };
        budget
            .reconcile(
                current,
                &[
                    CounterSnapshot {
                        dimension: "x-mbx-order-count-10s".into(),
                        window_start_ms: 0,
                        used: 2,
                    },
                    CounterSnapshot {
                        dimension: "x-mbx-used-weight-1m".into(),
                        window_start_ms: 0,
                        used: 0,
                    },
                ],
            )
            .unwrap();
        let policy = crate::input::AccountingTimePolicy {
            uncertainty_ms: 2,
            admission_ms: 70,
            timeout_ms: 30,
        };
        let crossing = policy.range(9_990).unwrap();
        assert_eq!(
            crossing,
            TimeRange {
                lower_ms: 9_988,
                upper_ms: 10_092
            }
        );
        let costs = used("x-mbx-order-count-10s", 1);
        assert_eq!(budget.admissible_count(&costs, current).unwrap(), 298);
        assert_eq!(budget.admissible_count(&costs, crossing).unwrap(), 0);
        assert!(!budget.admits_sequence(&[(&costs, Purpose::IncreaseRisk)], crossing));
        assert!(budget.admits_sequence(&[(&costs, Purpose::Safety)], current));
    }

    #[test]
    fn a_reported_counter_raises_every_window_the_response_may_fall_in() {
        let mut b = budget();
        let time = TimeRange {
            lower_ms: 9_000,
            upper_ms: 11_000,
        };
        b.observe(time, &used("x-mbx-order-count-10s", 7)).unwrap();
        let windows = &b.usage["x-mbx-order-count-10s"];
        assert_eq!(windows[&0].observed, 7);
        assert_eq!(windows[&10_000].observed, 7);
        // Never lowered by a later, smaller report.
        b.observe(time, &used("x-mbx-order-count-10s", 3)).unwrap();
        assert_eq!(b.usage["x-mbx-order-count-10s"][&10_000].observed, 7);
        // An unconfigured counter is refused, the budget unchanged.
        let before = serde_json::to_string(&b).unwrap();
        assert!(b.observe(time, &used("x-mbx-order-count-1m", 1)).is_err());
        assert_eq!(serde_json::to_string(&b).unwrap(), before);
    }
    #[test]
    fn a_late_report_for_retired_windows_changes_nothing_and_does_not_fail() {
        let mut b = budget();
        b.latest_server_lower_ms = 30_000;
        let late = TimeRange {
            lower_ms: 1_000,
            upper_ms: 2_000,
        };
        b.observe(late, &used("x-mbx-order-count-10s", 9)).unwrap();
        assert!(!b.usage.contains_key("x-mbx-order-count-10s"));
        // The minute window holding them is still open: it is raised.
        b.observe(late, &used("x-mbx-used-weight-1m", 40)).unwrap();
        assert_eq!(b.usage["x-mbx-used-weight-1m"][&0].observed, 40);
    }
}

#[cfg(test)]
mod throttle_tests {
    use super::*;
    fn budget() -> RequestBudget {
        let limits = BTreeMap::from([
            (
                "x-mbx-order-count-10s".to_owned(),
                Limit {
                    window_ms: 10_000,
                    capacity: 300,
                },
            ),
            (
                "x-mbx-used-weight-1m".to_owned(),
                Limit {
                    window_ms: 60_000,
                    capacity: 2400,
                },
            ),
        ]);
        RequestBudget::new(1, limits, 10, 10).unwrap()
    }
    #[test]
    fn a_throttle_without_retry_after_waits_out_the_longest_window_and_doubles_to_the_ban_ceiling()
    {
        let mut b = budget();
        assert_eq!(b.throttle.maximum_ms, 259_200_000);
        // Longest window (1 minute) plus the 5 s margin.
        assert_eq!(b.throttled(1_000, None, false).unwrap(), 66_000);
        assert_eq!(b.blocked_until_ms, 66_000);
        assert_eq!(b.throttled(66_000, None, false).unwrap(), 66_000 + 130_000);
        assert_eq!(b.throttle_streak, 2);
        for _ in 0..40 {
            b.throttled(1_000, None, false).unwrap();
        }
        assert_eq!(b.blocked_until_ms, 1_000 + DOCUMENTED_MAXIMUM_BAN_MS);
        assert_eq!(b.throttle_streak, 42);
    }
    #[test]
    fn a_ban_without_retry_after_takes_the_longest_documented_ban() {
        let mut b = budget();
        assert_eq!(
            b.throttled(5, None, true).unwrap(),
            5 + DOCUMENTED_MAXIMUM_BAN_MS
        );
    }
    #[test]
    fn retry_after_is_honoured_and_a_cooldown_never_shrinks() {
        let mut b = budget();
        assert_eq!(b.throttled(1_000, Some(2_000), false).unwrap(), 3_000);
        assert_eq!(b.blocked_until_ms, 3_000);
        b.throttled(1_000, None, true).unwrap();
        // A shorter Retry-After afterwards does not end the ban early.
        b.throttled(2_000, Some(1), true).unwrap();
        assert_eq!(b.blocked_until_ms, 1_000 + DOCUMENTED_MAXIMUM_BAN_MS);
    }
    #[test]
    fn the_first_success_after_the_cooldown_restarts_the_doubling() {
        let mut b = budget();
        b.throttled(0, None, false).unwrap();
        b.throttled(0, None, false).unwrap();
        // Not during the cooldown, and not without a throttle.
        assert!(b.throttle_settled(b.blocked_until_ms - 1).is_err());
        b.throttle_settled(b.blocked_until_ms).unwrap();
        assert_eq!(b.throttle_streak, 0);
        assert!(b.throttle_settled(u64::MAX).is_err());
        assert_eq!(b.throttled(200_000, None, false).unwrap(), 265_000);
    }
    #[test]
    fn an_operator_clears_only_the_cooldown_they_read() {
        let mut b = budget();
        assert!(b.clear_cooldown(0).is_err());
        let until = b.throttled(0, None, true).unwrap();
        assert!(b.clear_cooldown(until - 1).is_err());
        assert_eq!(b.blocked_until_ms, until);
        b.clear_cooldown(until).unwrap();
        assert_eq!((b.blocked_until_ms, b.throttle_streak), (0, 0));
    }
    #[test]
    fn the_policy_must_outlast_the_longest_window() {
        let mut b = budget();
        b.throttle.margin_ms = 0;
        assert!(b.throttled(0, None, false).is_err());
        let mut b = budget();
        b.throttle.maximum_ms = 60_000;
        assert!(b.validate_throttle().is_err());
        b.throttle.maximum_ms = 65_000;
        b.validate_throttle().unwrap();
    }
}

#[cfg(test)]
mod protection_tests {
    use super::*;
    #[test]
    fn new_orders_need_cancel_weight_even_when_the_order_has_zero_weight() {
        let time = TimeRange {
            lower_ms: 1,
            upper_ms: 2,
        };
        let mut budget = RequestBudget::new(
            1,
            BTreeMap::from([
                (
                    "orders".into(),
                    Limit {
                        capacity: 100,
                        window_ms: 60_000,
                    },
                ),
                (
                    "weight".into(),
                    Limit {
                        capacity: 100,
                        window_ms: 60_000,
                    },
                ),
            ]),
            10,
            10,
        )
        .unwrap();
        budget
            .reconcile(
                time,
                &[
                    CounterSnapshot {
                        dimension: "orders".into(),
                        window_start_ms: 0,
                        used: 0,
                    },
                    CounterSnapshot {
                        dimension: "weight".into(),
                        window_start_ms: 0,
                        used: 0,
                    },
                ],
            )
            .unwrap();
        budget.open_exclusive_windows(time, 0).unwrap();
        budget
            .protect(Costs::from([("weight".into(), 20)]))
            .unwrap();
        budget
            .observe(time, &Costs::from([("weight".into(), 81)]))
            .unwrap();
        let costs = Costs::from([("orders".into(), 1)]);
        let before = serde_json::to_vec(&budget).unwrap();
        assert!(
            budget
                .reserve("risk", 1, costs.clone(), time, Purpose::IncreaseRisk)
                .is_err()
        );
        assert_eq!(serde_json::to_vec(&budget).unwrap(), before);
        // Protective action can still use its own remaining order capacity.
        budget
            .reserve("safety", 1, costs, time, Purpose::Safety)
            .unwrap();
    }

    #[test]
    fn an_admitted_order_is_rechecked_when_protection_weight_is_consumed() {
        let time = TimeRange {
            lower_ms: 1,
            upper_ms: 2,
        };
        let mut budget = RequestBudget::new(
            1,
            BTreeMap::from([
                (
                    "orders".into(),
                    Limit {
                        capacity: 100,
                        window_ms: 60_000,
                    },
                ),
                (
                    "weight".into(),
                    Limit {
                        capacity: 100,
                        window_ms: 60_000,
                    },
                ),
            ]),
            10,
            10,
        )
        .unwrap();
        budget
            .reconcile(
                time,
                &[
                    CounterSnapshot {
                        dimension: "orders".into(),
                        window_start_ms: 0,
                        used: 0,
                    },
                    CounterSnapshot {
                        dimension: "weight".into(),
                        window_start_ms: 0,
                        used: 0,
                    },
                ],
            )
            .unwrap();
        budget.open_exclusive_windows(time, 0).unwrap();
        budget
            .protect(Costs::from([("weight".into(), 20)]))
            .unwrap();
        let serial = budget
            .reserve(
                "risk",
                1,
                Costs::from([("orders".into(), 1)]),
                time,
                Purpose::IncreaseRisk,
            )
            .unwrap();
        budget
            .observe(time, &Costs::from([("weight".into(), 81)]))
            .unwrap();
        let before = serde_json::to_vec(&budget).unwrap();
        assert!(budget.begin_attempt("risk", 1, serial, time).is_err());
        assert_eq!(serde_json::to_vec(&budget).unwrap(), before);
    }
}
