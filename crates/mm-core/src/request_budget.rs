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
    /// Dimensions whose cost a venue counter reported on this request's own
    /// response already includes (`observe`): its single possible window
    /// counts the cost once, in `observed`, instead of again in `attempted`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub reflected: std::collections::BTreeSet<String>,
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
/// One fixed request window at the budget's proven server time (final
/// design §4: the remaining quota of each request window, the part held by
/// requests in flight, and the time to its reset).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowState {
    pub dimension: String,
    pub window_ms: u64,
    pub capacity: u64,
    /// Capacity less observed, attempted and reserved use and the reserve
    /// protected for safety requests: what an economic request may use.
    pub remaining: u64,
    /// Use reserved or attempted by requests not yet counted by the venue.
    pub in_flight: u64,
    /// From the proven server time to the end of the window it lies in:
    /// the true time to reset is at most this.
    pub to_reset_ms: u64,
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestBudget {
    pub token_buckets: BTreeMap<String, TokenBucket>,
    pub token_states: BTreeMap<String, TokenState>,
    pub version: u64,
    pub last_serial: u64,
    pub limits: BTreeMap<String, Limit>,
    pub protected: Costs,
    pub usage: imbl::OrdMap<String, imbl::OrdMap<u64, Usage>>,
    pub reservations: imbl::OrdMap<String, Reservation>,
    #[serde(skip)]
    retirement_index: imbl::OrdSet<(u64, u64, String)>,
    pub latest_server_lower_ms: u64,
    pub blocked_until_ms: u64,
    /// Cooldown of a rate limit without `Retry-After` (`ThrottlePolicy`).
    pub throttle: ThrottlePolicy,
    /// Rate-limited responses since the last successful one after a cooldown.
    pub throttle_streak: u32,
    #[serde(skip_deserializing)]
    pub ready: bool,
}
/// The widest server-time range a request can be accounted over: Binance
/// refuses a signed request whose `recvWindow` exceeds 60000 ms (General
/// Info, timing security), so no evidence range the venue would accept a
/// request within is wider. With it, the windows one request spans in a
/// dimension are at most `MAXIMUM_ACCOUNTING_RANGE_MS / window_ms + 2`:
/// derived from the official rule and the dimension's own window, never a
/// configured count. The live reservations are bounded by the venue's own
/// capacities: admission charges every possible window, each of which must
/// hold a server-counter baseline and stay within its `capacity`.
pub const MAXIMUM_ACCOUNTING_RANGE_MS: u64 = 60_000;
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
    ) -> Result<Self> {
        validate_limits(version, &limits)?;
        Ok(Self {
            token_buckets: BTreeMap::new(),
            token_states: BTreeMap::new(),
            version,
            last_serial: 0,
            limits,
            protected: Costs::new(),
            usage: imbl::OrdMap::new(),
            reservations: imbl::OrdMap::new(),
            retirement_index: imbl::OrdSet::new(),
            latest_server_lower_ms: 0,
            blocked_until_ms: 0,
            throttle: ThrottlePolicy::default(),
            throttle_streak: 0,
            ready: false,
        })
    }
    /// Validate the full persisted accounting graph at a recovery boundary.
    /// Ordinary transactions maintain these relations incrementally.
    pub(crate) fn validate_restored(&mut self) -> Result<()> {
        self.validate_accounting()?;
        self.retirement_index = self.reservations.iter()
            .filter_map(|(id, reservation)| Self::retirement_key(&self.limits, id, reservation).transpose())
            .collect::<Result<_>>()?;
        Ok(())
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
                || r.reflected.iter().any(|dimension| {
                    r.windows.get(dimension).is_none_or(|starts| starts.len() != 1)
                        || matches!(r.state, AttemptState::Prepared | AttemptState::Abandoned)
                })
            {
                return Err("invalid restored request identity/schema".into());
            }
            self.validate_costs(&r.costs)?;
            for (dimension, cost) in &r.costs {
                let starts = self.window_starts(dimension, r.interval)?;
                if r.windows.get(dimension).is_none_or(|saved| !starts.clone().eq(saved.iter().copied())) {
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
                        | AttemptState::Resolved
                            if !r.reflected.contains(dimension) =>
                        {
                            value.1 = value
                                .1
                                .checked_add(*cost)
                                .ok_or("restored attempt overflow")?
                        }
                        AttemptState::Attempted
                        | AttemptState::Unknown
                        | AttemptState::Resolved
                        | AttemptState::Abandoned => {}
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
        // Persistent maps make this snapshot constant-time in the retained
        // request history. Mutations copy only the affected tree paths, while
        // the staged value preserves all-or-nothing transaction semantics.
        let mut next = self.clone();
        let result = action(&mut next)?;
        *self = next;
        Ok(result)
    }
    fn retirement_key(
        limits: &BTreeMap<String, Limit>, id: &str, request: &Reservation,
    ) -> Result<Option<(u64, u64, String)>> {
        if !id.starts_with("service/")
            && !matches!(request.state, AttemptState::Resolved | AttemptState::Abandoned)
        {
            return Ok(None);
        }
        let mut latest_end = 0;
        for (dimension, starts) in &request.windows {
            let width = limits.get(dimension).ok_or("unknown request retirement dimension")?.window_ms;
            for start in starts {
                let Some(end) = start.checked_add(width) else {
                    return Ok(None);
                };
                latest_end = latest_end.max(end);
            }
        }
        Ok(Some((latest_end, request.serial, id.to_owned())))
    }
    /// Window starts intersecting the inclusive server-time evidence range.
    pub fn window_starts(
        &self,
        dimension: &str,
        time: TimeRange,
    ) -> Result<impl Iterator<Item = u64> + Clone + use<>> {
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
        if time.upper_ms - time.lower_ms > MAXIMUM_ACCOUNTING_RANGE_MS
            || count > MAXIMUM_ACCOUNTING_RANGE_MS / limit.window_ms + 2
        {
            return Err("time uncertainty wider than any range the venue accepts a request within".into());
        }
        let width = limit.window_ms;
        // last was obtained by dividing upper_ms by width, so even
        // the largest emitted start is representable and <= upper_ms.
        Ok((first..=last).map(move |index| index * width))
    }
    /// Advance the budget clock; returns `time` with its lower bound raised
    /// to the proven one, the range a request admitted now is sent within.
    fn advance(&mut self, time: TimeRange) -> Result<TimeRange> {
        time.validate()?;
        let admitted = TimeRange {
            lower_ms: time.lower_ms.max(self.latest_server_lower_ms),
            upper_ms: time.upper_ms.max(self.latest_server_lower_ms),
        };
        // Stream workers and the driver sample their accounting ranges on
        // their own threads and the writer applies them in arrival order,
        // so an earlier-sampled range can arrive after a later one. A lower
        // bound once proven stays proven: the budget clock keeps the
        // largest, and each reservation is still charged over its own range.
        // (A real clock step is handled as a clock discontinuity.)
        if time.lower_ms < self.latest_server_lower_ms {
            return Ok(admitted);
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
        let expired: Vec<_> = self.usage.iter().map(|(dimension, windows)| {
            let width = self.limits.get(dimension)
                .ok_or("unknown retained rate dimension")?.window_ms;
            let starts = windows.iter().take_while(|(start, _)| {
                start.checked_add(width).is_some_and(|end| end <= time.lower_ms)
            }).map(|(start, _)| *start).collect::<Vec<_>>();
            Ok((dimension.clone(), starts))
        }).collect::<Result<_>>()?;
        for (dimension, starts) in expired {
            if let Some(windows) = self.usage.get_mut(&dimension) {
                for start in starts {
                    windows.remove(&start);
                }
                if windows.is_empty() {
                    self.usage.remove(&dimension);
                }
            }
        }
        Ok(admitted)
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
            // A response's own range: it may predate the budget clock.
            next.advance(time).map(|_| ())?;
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
            // Unknown windows remain absent. Only requests whose cost
            // touches such a window need to wait for its reset.
            for ((dimension, start), count) in received {
                if !next.window_starts(&dimension, time)?.any(|window| window == start) {
                    return Err("counter evidence outside its accounting time".into());
                }
                let usage = next.usage.entry(dimension).or_default().entry(start).or_default();
                usage.observed = usage.observed.max(count);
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
                return Err("exclusive scope proof missing".into());
            }
            let time = next.advance(time)?;
            for key in next.token_buckets.keys() {
                // No historical credit can be inferred from ownership.
                next.token_states.entry(key.clone()).or_insert(TokenState {
                    credit_units: 0,
                    updated_ms: exclusive_since_ms,
                });
            }
            let dimensions: Vec<_> = next.limits.keys().cloned().collect();
            for dimension in dimensions {
                for start in next.window_starts(&dimension, time)? {
                    if start < exclusive_since_ms { continue; }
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

    /// Check whether opening proven-exclusive counter windows changes the
    /// persisted usage state. The single writer performs the update only when
    /// this check succeeds, so callers do not clone and fingerprint the full
    /// request history on every scheduler turn.
    pub fn needs_exclusive_windows(
        &self,
        time: TimeRange,
        exclusive_since_ms: u64,
    ) -> Result<bool> {
        if !self.ready {
            return Err("exclusive scope proof missing".into());
        }
        time.validate()?;
        let admitted = TimeRange {
            lower_ms: time.lower_ms.max(self.latest_server_lower_ms),
            upper_ms: time.upper_ms.max(self.latest_server_lower_ms),
        };
        if self.token_buckets.keys().any(|key| !self.token_states.contains_key(key)) {
            return Ok(true);
        }
        for (dimension, limit) in &self.limits {
            if self.usage.get(dimension).and_then(|windows| windows.iter().next())
                .is_some_and(|(start, _)| {
                    start.checked_add(limit.window_ms)
                        .is_some_and(|end| end <= admitted.lower_ms)
                }) {
                return Ok(true);
            }
            for start in self.window_starts(dimension, admitted)? {
                if start < exclusive_since_ms { continue; }
                if !self.usage.get(dimension).is_some_and(|windows| windows.contains_key(&start)) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// New risk requires room for the whole independent protective plan,
    /// including dimensions the risk request itself does not consume (for
    /// example a zero-weight order still needs IP weight to cancel/reconcile).
    /// Every fixed window at the proven server time `latest_server_lower_ms`
    /// of the dimensions `charged` names (those an economic command spends:
    /// a window no such command is charged in constrains none of them).
    /// Unknown without the server-counter baseline of such a window.
    pub fn window_states(&self, charged: impl Fn(&str) -> bool) -> Result<Vec<WindowState>> {
        let now = self.latest_server_lower_ms;
        let mut states = Vec::with_capacity(self.limits.len());
        for (dimension, limit) in self.limits.iter().filter(|(dimension, _)| charged(dimension)) {
            if limit.window_ms == 0 {
                return Err("invalid request window duration".into());
            }
            let start = now / limit.window_ms * limit.window_ms;
            let Some(usage) = self.usage.get(dimension).and_then(|windows| windows.get(&start)) else {
                // No spendable headroom in this dimension. Unrelated
                // actions, in particular Keep, can still be valued.
                states.push(WindowState {
                    dimension: dimension.clone(), window_ms: limit.window_ms,
                    capacity: limit.capacity, remaining: 0, in_flight: 0,
                    to_reset_ms: start.checked_add(limit.window_ms).ok_or("window end overflow")? - now,
                });
                continue;
            };
            let protected = self.protected.get(dimension).copied().unwrap_or(0);
            let used = usage.upper_bound()?.checked_add(protected).ok_or("request usage overflow")?;
            states.push(WindowState {
                dimension: dimension.clone(),
                window_ms: limit.window_ms,
                capacity: limit.capacity,
                remaining: limit.capacity.saturating_sub(used),
                in_flight: usage.attempted.checked_add(usage.reserved).ok_or("request usage overflow")?,
                to_reset_ms: start.checked_add(limit.window_ms).ok_or("window end overflow")? - now,
            });
        }
        Ok(states)
    }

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
            for start in self.window_starts(dimension, time)? {
                let usage = self
                    .usage
                    .get(dimension)
                    .and_then(|windows| windows.get(&start))
                    .ok_or("missing server-counter baseline for possible request window")?;
                let used = usage.upper_bound()?;
                if used
                    .checked_add(*reserve)
                    .ok_or("protected request cost overflow")?
                    > self.limits[dimension].capacity
                {
                    return Err(format!(
                        "shared venue request capacity exceeded: {dimension} window {start} used {used} + protected {reserve} > {}",
                        self.limits[dimension].capacity
                    ));
                }
            }
        }
        Ok(())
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
            {
                return Err("request identity/capacity violation".into());
            }
            next.validate_costs(&costs)?;
            let time = next.advance(time)?;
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
                let starts: Vec<_> = next.window_starts(dimension, time)?.collect();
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
                        return Err(format!(
                            "shared venue request capacity exceeded: {dimension} window {start} needs {required} > {}",
                            next.limits[dimension].capacity
                        ));
                    }
                    bucket.reserved = bucket
                        .reserved
                        .checked_add(*cost)
                        .ok_or("reservation overflow")?;
                }
                windows.insert(dimension.clone(), starts);
            }
            let request = Reservation {
                serial,
                version,
                purpose,
                interval: time,
                costs,
                windows,
                state: AttemptState::Prepared,
                reflected: Default::default(),
            };
            if let Some(key) = Self::retirement_key(&next.limits, id, &request)? {
                next.retirement_index.insert(key);
            }
            next.reservations.insert(id.into(), request);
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
            let time = next.advance(time)?;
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
    pub fn mark_unknown(&mut self, id: &str, serial: u64) -> Result<()> {
        // Attempted, Unknown, and Resolved have identical usage debits, so
        // changing transport certainty cannot invalidate aggregate accounting.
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
        // This transition records certainty only and does not refund capacity.
        let request = self.reservations.get(id).ok_or("missing request")?;
        if request.serial != serial
            || !matches!(
                request.state,
                AttemptState::Attempted | AttemptState::Unknown | AttemptState::Resolved
            )
        {
            return Err("unattempted response".into());
        }
        let mut resolved = request.clone();
        resolved.state = AttemptState::Resolved;
        let retirement = Self::retirement_key(&self.limits, id, &resolved)?;
        self.reservations.get_mut(id).ok_or("missing request")?.state = AttemptState::Resolved;
        if let Some(key) = retirement {
            self.retirement_index.insert(key);
        }
        Ok(())
    }

    /// Check whether the writer needs to journal request retirement.
    pub fn has_retirable_requests(&self, time: TimeRange) -> Result<bool> {
        time.validate()?;
        let lower_ms = time.lower_ms.max(self.latest_server_lower_ms);
        Ok(self.retirement_index.iter().next()
            .is_some_and(|(expires_ms, _, _)| *expires_ms <= lower_ms))
    }

    /// Retire identities only after every possible accounting window has ended.
    /// Persistent serials prevent late replies from targeting a reused name.
    pub(crate) fn retire_expired_requests(&mut self, time: TimeRange) -> Result<()> {
        self.transact(|next| {
            let time = next.advance(time)?;
            let retired: Vec<_> = next.retirement_index.iter()
                .take_while(|(expires_ms, _, _)| *expires_ms <= time.lower_ms)
                .cloned().collect();
            for (expires_ms, serial, id) in retired {
                let key = (expires_ms, serial, id);
                next.reservations.remove(&key.2);
                next.retirement_index.remove(&key);
            }
            Ok(())
        })
    }

    /// Release reservations for commands durably abandoned before transport.
    /// Attempted requests are never included, so consumed capacity is kept.
    pub(crate) fn abandon_prepared_commands(&mut self, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.transact(|next| {
            for id in ids {
                let Some(request) = next.reservations.get(id) else {
                    continue;
                };
                if request.state != AttemptState::Prepared {
                    continue;
                }
                let request = request.clone();
                for (dimension, cost) in &request.costs {
                    for start in request.windows.get(dimension).ok_or("missing request windows")? {
                        if let Some(usage) = next.usage.get_mut(dimension)
                            .and_then(|windows| windows.get_mut(start))
                        {
                            usage.reserved = usage.reserved.checked_sub(*cost)
                                .ok_or("abandoned request reservation underflow")?;
                        }
                    }
                }
                next.reservations.remove(id);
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
    pub fn observe(
        &mut self,
        time: TimeRange,
        used: &BTreeMap<String, u64>,
        request: Option<&str>,
    ) -> Result<()> {
        self.transact(|next| {
            for (dimension, count) in used {
                let width = next
                    .limits
                    .get(dimension)
                    .ok_or("unknown counter dimension")?
                    .window_ms;
                let mut starts = next.window_starts(dimension, time)?;
                let unique = starts.clone().nth(1).is_none();
                for start in &mut starts {
                    if !unique && !next.usage.get(dimension).is_some_and(|windows| windows.contains_key(&start)) {
                        continue;
                    }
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
            // The venue counts a request in the counter its own response
            // reports. When that request had one possible window and the
            // response time lies in it alone, the counter (now a lower bound
            // of `observed`) includes its cost: keep it out of `attempted`.
            let Some(id) = request else { return Ok(()) };
            let Some(reservation) = next.reservations.get(id).cloned() else {
                return Ok(());
            };
            if matches!(reservation.state, AttemptState::Prepared | AttemptState::Abandoned) {
                return Ok(());
            }
            for dimension in used.keys() {
                let (Some(cost), Some([start])) = (
                    reservation.costs.get(dimension),
                    reservation.windows.get(dimension).map(Vec::as_slice),
                ) else {
                    continue;
                };
                if reservation.reflected.contains(dimension)
                    || used[dimension] < *cost
                    || !next.window_starts(dimension, time)?.eq([*start])
                {
                    continue;
                }
                let Some(bucket) = next.usage.get_mut(dimension).and_then(|w| w.get_mut(start))
                else {
                    continue;
                };
                bucket.attempted = bucket
                    .attempted
                    .checked_sub(*cost)
                    .ok_or("reflected attempt accounting underflow")?;
                next.reservations
                    .get_mut(id)
                    .ok_or("missing request")?
                    .reflected
                    .insert(dimension.clone());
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
                let factor = 2_u64.saturating_pow(self.throttle_streak);
                first.saturating_mul(factor).min(self.throttle.maximum_ms)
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
        let attempted: Vec<_> = self.reservations.iter()
            .filter(|(_, request)| request.state == AttemptState::Attempted)
            .map(|(id, _)| id.clone()).collect();
        for id in attempted {
            if let Some(request) = self.reservations.get_mut(&id) {
                request.state = AttemptState::Unknown;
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
    /// Admit and debit a command using the current venue capability costs.
    pub(crate) fn begin_command_attempt(
        &mut self, command_id: u64, kind: &str, time: TimeRange, purpose: Purpose,
    ) -> Result<u64> {
        let costs = self.command_costs.get(kind).ok_or("request costs absent")?.clone();
        let id = format!("core/{command_id}");
        self.budget.transact(|budget| {
            let version = budget.version;
            let serial = budget.reserve(&id, version, costs, time, purpose)?;
            budget.begin_attempt(&id, version, serial, time)?;
            Ok(serial)
        })
    }

    pub fn new(
        version: u64,
        limits: BTreeMap<String, Limit>,
        command_costs: BTreeMap<String, Costs>,
    ) -> Result<Self> {
        let budget = RequestBudget::new(version, limits)?;
        for kind in ["place", "cancel", "ws_cancel", "amend", "reduce"] {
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

    /// Conservative upper bound on command attempts over a finite operating
    /// interval. Each command consumes at least one fixed-window dimension.
    /// The bound grants every intersected window its
    /// full configured capacity, so existing use and non-command traffic only
    /// make the realized number smaller.
    pub fn maximum_command_attempts(
        &self,
        operating_duration_ms: u64,
        time_policy: crate::input::AccountingTimePolicy,
    ) -> Result<u128> {
        if time_policy.uncertainty_ms == 0
            || time_policy.timeout_ms == 0
            || time_policy.admission_ms < time_policy.timeout_ms
        {
            return Err("invalid request accounting time policy".into());
        }
        let uncertainty = u128::from(time_policy.uncertainty_ms)
            .checked_mul(2)
            .ok_or("request clock uncertainty overflow")?;
        let accounting_span_ms = u128::from(operating_duration_ms)
            .checked_add(uncertainty)
            .and_then(|span| span.checked_add(u128::from(time_policy.admission_ms)))
            .and_then(|span| span.checked_add(u128::from(time_policy.timeout_ms)))
            .ok_or("request accounting span overflow")?;
        let command_kinds = ["place", "amend", "cancel", "ws_cancel", "reduce"];
        let mut shared_bound = None::<u128>;
        let mut per_kind = [None::<u128>; 5];
        for (dimension, limit) in &self.budget.limits {
            if limit.window_ms == 0 {
                return Err("invalid request window duration".into());
            }
            let windows = accounting_span_ms
                .div_ceil(u128::from(limit.window_ms))
                .checked_add(1)
                .ok_or("request window count overflow")?;
            // A request must fit in one window. Spare capacity smaller than
            // its cost does not carry into the next window.
            let attempts_at_cost = |cost: u64| -> Result<u128> {
                let per_window = limit.capacity.checked_div(cost).ok_or("zero command cost")?;
                windows.checked_mul(u128::from(per_window))
                    .ok_or_else(|| "request window capacity overflow".into())
            };
            let mut covered = 0;
            let mut minimum_cost = u64::MAX;
            for (bound, kind) in per_kind.iter_mut().zip(command_kinds) {
                if let Some(&cost) = self.command_costs.get(kind).and_then(|costs| costs.get(dimension)) {
                    let attempts = attempts_at_cost(cost)?;
                    *bound = Some(bound.map_or(attempts, |prior| prior.min(attempts)));
                    covered += 1;
                    minimum_cost = minimum_cost.min(cost);
                }
            }
            if covered == command_kinds.len() {
                let attempts = attempts_at_cost(minimum_cost)?;
                shared_bound = Some(shared_bound.map_or(attempts, |prior| prior.min(attempts)));
            }
        }
        // Each attempt belongs to exactly one command kind. Summing individual
        // maxima is conservative even when several kinds share counters.
        let mut total = Some(0u128);
        for bound in per_kind {
            let bound = bound.ok_or("command lacks a fixed-window cost")?;
            total = total.and_then(|sum| sum.checked_add(bound));
        }
        shared_bound.into_iter().chain(total).min().ok_or_else(|| "command count overflow".into())
    }
}

#[cfg(test)]
mod command_pool_tests {
    use super::*;

    const REST_WEIGHT: &str = "x-mbx-used-weight-1m";
    const ORDERS: &str = "x-mbx-order-count-10s";
    const WS_WEIGHT: &str = "ws-fapi-used-weight-1m";

    /// The three pools a command can draw on, with the official per-kind
    /// costs (each command's `Intent::cost_kind` with the configured
    /// `command_costs`, checked by `binance_request_load::validate_capability_costs`):
    /// place, amend and reduce count one order and no
    /// IP weight on either transport; an ordinary cancel (ws-fapi
    /// `order.cancel`) one WebSocket weight; a protective REST cancel one
    /// REST weight and one WebSocket weight (REST order requests count
    /// against the WebSocket limit too).
    fn requests() -> ManagedRequests {
        let limits = BTreeMap::from([
            (REST_WEIGHT.to_string(), Limit { window_ms: 60_000, capacity: 2_400 }),
            (ORDERS.to_string(), Limit { window_ms: 10_000, capacity: 300 }),
            (WS_WEIGHT.to_string(), Limit { window_ms: 60_000, capacity: 2_400 }),
        ]);
        let one = |dimensions: &[&str]| -> Costs { dimensions.iter().map(|dimension| (dimension.to_string(), 1)).collect() };
        let costs = BTreeMap::from([
            ("place".to_string(), one(&[ORDERS])),
            ("amend".to_string(), one(&[ORDERS])),
            ("reduce".to_string(), one(&[ORDERS])),
            ("ws_cancel".to_string(), one(&[WS_WEIGHT])),
            ("cancel".to_string(), one(&[REST_WEIGHT, WS_WEIGHT])),
        ]);
        let mut requests = ManagedRequests::new(1, limits, costs).unwrap();
        let time = TimeRange { lower_ms: 60_000, upper_ms: 60_001 };
        let snapshots: Vec<CounterSnapshot> = [REST_WEIGHT, ORDERS, WS_WEIGHT].into_iter()
            .map(|dimension| CounterSnapshot { dimension: dimension.to_string(), window_start_ms: 60_000, used: 0 })
            .collect();
        requests.budget.reconcile(time, &snapshots).unwrap();
        requests
    }

    fn charged(requests: &ManagedRequests) -> [u64; 3] {
        [REST_WEIGHT, ORDERS, WS_WEIGHT].map(|dimension| requests.budget.usage.get(dimension).map_or(0, |windows| {
            windows.values().map(|usage| usage.upper_bound().unwrap()).sum()
        }))
    }

    /// Each command's Attempt draws on its own pools once: an economic
    /// cancel only on the WebSocket pool, a protective cancel on the REST
    /// and the WebSocket pools, a place, an amendment and a reduction only on
    /// the orders count. A second Attempt of the same command is refused, so
    /// no command is charged twice (the ws-fapi send admits nothing more:
    /// the Core's Attempt is its one admission).
    #[test]
    fn each_command_draws_on_its_pools_once() {
        let mut requests = requests();
        let time = TimeRange { lower_ms: 60_000, upper_ms: 60_001 };
        let mut expected = [0u64; 3];
        for (id, kind, purpose, cost) in [
            (1, "place", Purpose::IncreaseRisk, [0, 1, 0]),
            (2, "amend", Purpose::IncreaseRisk, [0, 1, 0]),
            (3, "ws_cancel", Purpose::Safety, [0, 0, 1]),
            (4, "cancel", Purpose::Safety, [1, 0, 1]),
            (5, "reduce", Purpose::Safety, [0, 1, 0]),
        ] {
            requests.begin_command_attempt(id, kind, time, purpose).unwrap();
            for (total, added) in expected.iter_mut().zip(cost) {
                *total += added;
            }
            assert_eq!(charged(&requests), expected, "{kind}");
            assert!(requests.begin_command_attempt(id, kind, time, purpose).is_err(), "{kind} charged twice");
            assert_eq!(charged(&requests), expected, "{kind}");
        }
    }
}
