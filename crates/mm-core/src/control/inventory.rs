use super::interval::Interval;
use super::kernel::{InventoryReview, KernelInput};
use super::reward::OperatingConstraints;
use super::terminal::{TerminalExitEvidence, TerminalOpeningState};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Operation limits and host-aware admission for rebuildable solver buffers.
/// Plain work counters remain usable by independent numerical callers.
pub trait SolverWork {
    fn remaining(&self) -> usize;
    fn charge(&mut self, amount: usize) -> Result<()>;
    fn reserve(&mut self, additional_bytes: usize) -> Result<()>;
    /// Admit memory only, whatever the time: for work that publishes what
    /// it has when its time ends.
    fn reserve_memory(&mut self, additional_bytes: usize) -> Result<()> { self.reserve(additional_bytes) }
    /// Wall time left before the deadline, when the budget has one.
    fn time_left(&self) -> Option<std::time::Duration> { None }
}

/// CPU time the calling thread has consumed (`CLOCK_THREAD_CPUTIME_ID`):
/// what a stage of a solve needed, apart from the time it waited for the
/// host or for the foreground (R3 §16.3, CPU and steal measured apart).
/// `None` where the platform has no per-thread CPU clock.
pub fn thread_cpu_ns() -> Option<u64> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // SAFETY: `time` is a valid out-pointer for the duration of the call.
        let time = unsafe {
            let mut time: libc::timespec = std::mem::zeroed();
            (libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) == 0).then_some(time)
        }?;
        u64::try_from(time.tv_sec).ok()?.checked_mul(1_000_000_000)?
            .checked_add(u64::try_from(time.tv_nsec).ok()?)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

impl SolverWork for usize {
    fn remaining(&self) -> usize { *self }
    fn charge(&mut self, amount: usize) -> Result<()> {
        *self = self.checked_sub(amount).ok_or("inventory solver budget exhausted")?;
        Ok(())
    }
    fn reserve(&mut self, _additional_bytes: usize) -> Result<()> { Ok(()) }
}

/// The caller supplies resource observations from the running deployment.
/// Each buffer admission uses current headroom, including live readers holding prior publications.
///
/// The deadline is read on a schedule amortized over the work, not on every
/// charge (reading the clock per unit of work cost more than the work in
/// the live search) and not every fixed number of charges: after each read
/// the next one is due once the work done reaches, at the rate measured so
/// far (work charged per nanosecond since the budget began), the work of
/// half the time then left, at the slower of the rate since the budget
/// began and the rate over the last interval. Reads therefore come closer together as the
/// deadline nears, their number grows only with the logarithm of the
/// budget over the time of one charge, and a rate that drops (CPU stolen,
/// preempted) is seen at the next read.
pub struct ResourceLimitedWork {
    remaining: usize,
    deadline: std::time::Instant,
    check: fn(usize) -> Result<()>,
    started: std::time::Instant,
    /// Work charged (and buffers admitted, one unit each) since `started`,
    /// and the total at which the deadline is read next.
    charged: u64,
    next_read: u64,
    /// The last read: when, and the work charged by then.
    last_read: Option<(std::time::Instant, u64)>,
}

impl ResourceLimitedWork {
    /// Wall time a background solve may spend on a result that is used from
    /// its installation until `until_ns`, both counted from the cut at
    /// `from_ns`: half of that window, so the published result stays usable
    /// at least as long as it took. The one budget of the continuation and
    /// reference solves and of the admission that decides whether to start
    /// them.
    pub fn budget(from_ns: u64, until_ns: u64) -> std::time::Duration {
        std::time::Duration::from_nanos(until_ns.saturating_sub(from_ns) / 2)
    }

    pub fn new(maximum: usize, check: fn(usize) -> Result<()>, started: std::time::Instant, duration: std::time::Duration) -> Result<Self> {
        let deadline = started.checked_add(duration).ok_or("solver time budget overflow")?;
        Ok(Self { remaining: maximum, deadline, check, started, charged: 0, next_read: 0, last_read: None })
    }

    /// Count `units` of work and read the deadline when it is due.
    fn clock(&mut self, units: usize) -> Result<()> {
        self.charged = self.charged.saturating_add(u64::try_from(units).unwrap_or(u64::MAX));
        if self.charged < self.next_read {
            return Ok(());
        }
        let now = std::time::Instant::now();
        if now >= self.deadline {
            return Err("Unknown: inventory solver resource admission stopped: publication deadline".into());
        }
        let left = self.deadline.saturating_duration_since(now).as_nanos();
        // The work of half the time left at the slower of two measured
        // rates: since the budget began, and over the last interval between
        // reads (a rate that fell recently, CPU stolen or preempted, is not
        // averaged away by a faster start). Without a measurable rate yet,
        // the next charge reads the clock again.
        let rate = |from: std::time::Instant, work: u64| -> Option<(u128, u128)> {
            let nanos = now.saturating_duration_since(from).as_nanos();
            (nanos != 0).then(|| (u128::from(self.charged.saturating_sub(work)), nanos))
        };
        let cumulative = rate(self.started, 0);
        let recent = self.last_read.and_then(|(at, work)| rate(at, work));
        let slower = match (cumulative, recent) {
            // work₁/ns₁ ≤ work₂/ns₂ ⇔ work₁·ns₂ ≤ work₂·ns₁.
            (Some(a), Some(b)) => Some(if a.0 * b.1 <= b.0 * a.1 { a } else { b }),
            (a, b) => a.or(b),
        };
        let ahead = slower.map_or(0, |(work, nanos)| work * left / (2 * nanos));
        self.next_read = self.charged.saturating_add(u64::try_from(ahead).unwrap_or(u64::MAX).max(1));
        self.last_read = Some((now, self.charged));
        Ok(())
    }

    pub(super) fn limit_duration(&mut self, started: std::time::Instant, duration: std::time::Duration) -> Result<()> {
        let deadline = started.checked_add(duration).ok_or("solver time budget overflow")?;
        self.deadline = self.deadline.min(deadline);
        // The read schedule was set for the old deadline.
        self.next_read = self.charged;
        self.check_time()
    }

    fn check_time(&self) -> Result<()> {
        if std::time::Instant::now() >= self.deadline {
            return Err("Unknown: inventory solver resource admission stopped: publication deadline".into());
        }
        Ok(())
    }
}

impl SolverWork for ResourceLimitedWork {
    fn time_left(&self) -> Option<std::time::Duration> {
        Some(self.deadline.saturating_duration_since(std::time::Instant::now()))
    }
    fn remaining(&self) -> usize { self.remaining }
    fn charge(&mut self, amount: usize) -> Result<()> {
        self.clock(amount)?;
        self.remaining.charge(amount)
    }
    fn reserve(&mut self, additional_bytes: usize) -> Result<()> {
        self.clock(1)?;
        self.reserve_memory(additional_bytes)
    }
    fn reserve_memory(&mut self, additional_bytes: usize) -> Result<()> {
        (self.check)(additional_bytes)
            .map_err(|reason| format!("Unknown: inventory solver resource admission stopped: {reason} ({additional_bytes} bytes)"))
    }
}

pub(crate) fn solver_resource_exhausted(reason: &str) -> bool {
    reason.starts_with("inventory solver budget exhausted")
        || reason.starts_with("Unknown: inventory solver resource admission stopped:")
}

pub(crate) fn reserve_solver_items<T>(work: &mut dyn SolverWork, count: usize) -> Result<()> {
    reserve_solver_buffers(work, &[(count, std::mem::size_of::<T>())])
}

pub(crate) fn reserve_solver_buffers(work: &mut dyn SolverWork, buffers: &[(usize, usize)]) -> Result<()> {
    let bytes = buffers.iter().try_fold(0usize, |total, &(count, item_bytes)| {
        count.checked_mul(item_bytes).and_then(|bytes| total.checked_add(bytes))
            .ok_or("inventory allocation size overflow")
    })?;
    work.reserve(bytes)
}

/// The point an enclosure holds, when the enclosure is only the outward
/// rounding of a computed point: its width is within sixteen units in the
/// last place of its magnitude (a handful of rounded operations on point
/// inputs). An enclosure wider than that is a range, not a point, and has
/// no point value: its center is never used as one (final design §14).
pub(super) fn validate_solver_settings(maximum_work: usize, poisson_tail: f64) -> Result<()> {
    if maximum_work == 0 || !(0.0 < poisson_tail && poisson_tail < 1.0) {
        return Err("invalid inventory solver budget or numerical tolerance".into());
    }
    Ok(())
}

/// Validate the solver budget settings.
pub fn validate_solver_budget(maximum_work: usize) -> Result<()> {
    if maximum_work == 0 {
        return Err("invalid inventory solver budget".into());
    }
    Ok(())
}

/// Affine operator (P, r) for Markov Reward propagation.
/// V_{n+1} = r + P V_n, represented as (P, r) where P is transition matrix and r is reward vector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AffineOperator {
    /// Transition matrix P: P[i][j] = probability from state i to state j
    pub transition: Vec<Vec<Interval>>,
    /// Reward vector r: r[i] = expected reward at state i
    pub reward: Vec<Interval>,
    /// Number of states
    pub state_count: usize,
}

impl AffineOperator {
    /// Identity operator: (I, 0), admitted against the caller's solve budget.
    pub fn identity(n: usize, work: &mut dyn SolverWork) -> Result<Self> {
        let matrix_items = n.checked_mul(n).ok_or("affine identity size overflow")?;
        reserve_solver_buffers(work, &[
            (matrix_items, std::mem::size_of::<Interval>()),
            (n, std::mem::size_of::<Interval>()),
        ])?;
        let mut transition = vec![vec![Interval::point(0.0); n]; n];
        for i in 0..n {
            transition[i][i] = Interval::point(1.0);
        }
        Ok(Self {
            transition,
            reward: vec![Interval::point(0.0); n],
            state_count: n,
        })
    }

    pub fn validate(&self) -> Result<()> {
        if self.transition.len() != self.state_count || self.reward.len() != self.state_count
            || self.transition.iter().any(|row| row.len() != self.state_count)
        {
            return Err("affine operator dimensions do not match its state count".into());
        }
        for row in &self.transition {
            for probability in row {
                probability.validate()?;
                if probability.lower < 0.0 || probability.upper > 1.0 {
                    return Err("affine transition probability is outside [0, 1]".into());
                }
            }
            if !Interval::sum(row.iter().copied())?.contains(1.0) {
                return Err("affine transition row does not enclose unit mass".into());
            }
        }
        for reward in &self.reward {
            reward.validate()?;
        }
        Ok(())
    }

    /// Compose two affine operators: (P1, r1) ∘ (P2, r2) = (P1 P2, r1 + P1 r2)
    pub fn compose(&self, other: &Self, work: &mut dyn SolverWork) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        if self.state_count != other.state_count {
            return Err("affine operator state count mismatch".into());
        }
        let n = self.state_count;
        let matrix_items = n.checked_mul(n).ok_or("affine composition size overflow")?;
        let operation_count = matrix_items.checked_mul(n).ok_or("affine composition work overflow")?;
        work.charge(operation_count)?;
        reserve_solver_buffers(work, &[
            (matrix_items, std::mem::size_of::<Interval>()),
            (n, std::mem::size_of::<Interval>()),
        ])?;
        let mut transition = vec![vec![Interval::point(0.0); n]; n];
        for i in 0..n {
            for k in 0..n {
                let aik = self.transition[i][k];
                if aik.upper == 0.0 { continue; }
                for j in 0..n {
                    transition[i][j] = transition[i][j]
                        .add(aik.mul(other.transition[k][j])?)?;
                }
            }
            for probability in &mut transition[i] {
                *probability = probability.probability()?;
            }
        }
        let mut reward = vec![Interval::point(0.0); n];
        for i in 0..n {
            reward[i] = self.reward[i];
            for k in 0..n {
                reward[i] = reward[i].add(self.transition[i][k].mul(other.reward[k])?)?;
            }
        }
        let composed = Self { transition, reward, state_count: n };
        composed.validate()?;
        Ok(composed)
    }

    /// Binary doubling: (P, r) -> (P^2, r + P r)
    pub fn square(&self, work: &mut dyn SolverWork) -> Result<Self> {
        self.compose(self, work)
    }

    /// Exponentiation by squaring: compute (P^n, Σ_{k=0}^{n-1} P^k r)
    pub fn pow(&self, mut n: usize, work: &mut dyn SolverWork) -> Result<Self> {
        if n == 0 {
            return Self::identity(self.state_count, work);
        }
        let mut result = Self::identity(self.state_count, work)?;
        let matrix_items = self.state_count.checked_mul(self.state_count)
            .ok_or("affine power size overflow")?;
        reserve_solver_items::<Interval>(work, matrix_items)?;
        let mut base = self.clone();
        while n > 0 {
            if n & 1 == 1 {
                result = base.compose(&result, work)?;
            }
            n >>= 1;
            if n > 0 {
                base = base.square(work)?;
            }
        }
        Ok(result)
    }

    /// Apply r + P v. An unavailable continuation matters only on rows
    /// carrying possible positive mass to its state.
    pub fn apply(&self, v: &[Option<Interval>], work: &mut dyn SolverWork) -> Result<Vec<Option<Interval>>> {
        self.validate()?;
        if v.len() != self.state_count {
            return Err("value vector length mismatch".into());
        }
        let operations = self.state_count.checked_mul(self.state_count)
            .ok_or("affine application work overflow")?;
        work.charge(operations)?;
        reserve_solver_items::<Option<Interval>>(work, self.state_count)?;
        self.transition.iter().zip(&self.reward).map(|(row, reward)| {
            let mut sum = *reward;
            for (probability, value) in row.iter().zip(v) {
                if probability.upper == 0.0 {
                    continue;
                }
                let Some(value) = value else {
                    return Ok(None);
                };
                sum = sum.add(probability.mul(*value)?)?;
            }
            Ok(Some(sum))
        }).collect()
    }
}

/// Reference state for Markov Reward projection.
/// Represents a discretized inventory/order state with non-negative projection weights.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Ord, PartialOrd)]
#[serde(deny_unknown_fields)]
pub struct ReferenceState {
    pub inventory_lots: i64,
    pub side: Option<usize>,      // 0=bid, 1=ask, None=no order
    pub price_ticks: Option<i64>, // absolute venue price ticks
    pub remaining_lots: Option<u64>,
    pub queue_ahead_lots: Option<u64>,
    pub command_stage: Option<usize>, // 0=resting, 1=sent, 2=awaiting_receipt
}

/// Candidate reference values for finite-horizon affine propagation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceValue {
    /// Finite-horizon value enclosure. None denotes an uncovered dependency.
    pub values: Vec<Option<Interval>>,
    /// The reference states in the same order as values
    pub states: Vec<ReferenceState>,
    /// Operating end in nanoseconds
    pub operating_end_ns: u64,
    /// Grid step in seconds
    pub step_seconds: f64,
}

/// A settlement window with a frozen reference jump at its latest endpoint.
/// cash_by_state contains signed money amounts in the policy's state order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryFunding {
    pub settlement_ms: u64,
    pub earliest_ns: u64,
    pub earliest_remaining_seconds: f64,
    pub settlement_ns: u64,
    pub remaining_seconds: f64,
    pub cash_by_state: Vec<Interval>,
    pub cash: crate::facts::SettlementCash,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryBoundary {
    /// Funded signed inventory domain in lots. Terminal values live in the conditional exit evidence.
    pub inventory_lattice: std::ops::RangeInclusive<i64>,
    pub poisson_tail_tolerance: f64,
    pub maximum_solver_work: usize,
    /// Upper bound on place, amend, cancel and reduce requests through T,
    /// derived from fixed-window request caps and the time-accounting envelope.
    pub maximum_command_attempts: u128,
    /// Complete certified Funding schedule for this operating horizon.
    pub funding: Vec<InventoryFunding>,
}

impl InventoryBoundary {
    pub(crate) fn same_cash_boundary(&self, other: &Self) -> bool {
        self.inventory_lattice == other.inventory_lattice && self.funding == other.funding
    }

    pub fn lots(&self) -> impl DoubleEndedIterator<Item = i64> + '_ {
        self.inventory_lattice.clone()
    }

    pub fn covers_inventory(&self, lots: i64) -> bool {
        self.inventory_lattice.contains(&lots)
    }

    pub fn require_lattice_coverage(&self, lattice: &std::ops::RangeInclusive<i64>) -> Result<()> {
        if lattice.is_empty() {
            return Err("empty required inventory lattice".into());
        }
        if !self.covers_inventory(*lattice.start()) || !self.covers_inventory(*lattice.end()) {
            return Err("funded reference domain does not cover the inventory lattice".into());
        }
        Ok(())
    }

    pub(super) fn validate(&self) -> Result<()> {
        validate_solver_settings(self.maximum_solver_work, self.poisson_tail_tolerance)?;
        if self.inventory_lattice.is_empty() {
            return Err("empty inventory boundary".into());
        }
        let inventory_count = i128::from(*self.inventory_lattice.end())
            - i128::from(*self.inventory_lattice.start()) + 1;
        let mut previous: Option<&InventoryFunding> = None;
        for funding in &self.funding {
            if funding.settlement_ms == 0
                || !funding.remaining_seconds.is_finite() || funding.remaining_seconds < 0.0
                || !funding.earliest_remaining_seconds.is_finite()
                || funding.earliest_remaining_seconds < funding.remaining_seconds
                || funding.earliest_ns > funding.settlement_ns
                || previous.is_some_and(|later| funding.settlement_ns >= later.earliest_ns
                    || funding.remaining_seconds <= later.earliest_remaining_seconds
                    || funding.settlement_ms >= later.settlement_ms)
                || i128::try_from(funding.cash_by_state.len()).ok() != Some(inventory_count)
            {
                return Err("invalid inventory Funding schedule".into());
            }
            funding.cash.validate()?;
            for (cash, lots) in funding.cash_by_state.iter().zip(self.lots()) {
                cash.validate()?;
                if !cash.contains(funding.cash.at(lots)) {
                    return Err("Funding point cash is outside the inventory support".into());
                }
            }
            previous = Some(funding);
        }
        Ok(())
    }

    /// Build reference states from the inventory lattice and order configurations.
    /// Returns (states, state_to_index) for the reference projection.
    pub fn build_reference_states(
        &self,
        _review: &InventoryReview,
        cut: &super::select::ControlInputs<'_>,
        _input: &KernelInput<'_>,
        _constraints: &OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<(Vec<ReferenceState>, BTreeMap<ReferenceState, usize>)> {
        let mut states = Vec::new();
        let mut state_to_index = BTreeMap::new();

        // For each inventory in the terminal lattice, create reference states
        for lots in self.lots() {
            // State with no working order (Wait/Keep)
            let wait_state = ReferenceState {
                inventory_lots: lots,
                side: None,
                price_ticks: None,
                remaining_lots: None,
                queue_ahead_lots: None,
                command_stage: None,
            };
            reserve_solver_items::<ReferenceState>(work, 1)?;
            state_to_index.insert(wait_state.clone(), states.len());
            states.push(wait_state);

            self.append_working_order_states(lots, cut, &mut states, &mut state_to_index, work)?;
        }

        Ok((states, state_to_index))
    }

    fn append_working_order_states(
        &self,
        inventory_lots: i64,
        cut: &super::select::ControlInputs<'_>,
        states: &mut Vec<ReferenceState>,
        state_to_index: &mut BTreeMap<ReferenceState, usize>,
        work: &mut dyn SolverWork,
    ) -> Result<()> {
        let coverage = cut.book.coverage.as_ref()
            .ok_or("Unknown: reference projection requires covered BBO depth")?;
        let maximum_gross = self.inventory_lattice.start().unsigned_abs()
            .max(self.inventory_lattice.end().unsigned_abs());
        let inventory = i128::from(inventory_lots);
        let maximum_gross = i128::from(maximum_gross);
        let capacities = [maximum_gross - inventory, maximum_gross + inventory];
        let tick_atoms = i128::from(cut.tick_atoms);
        if tick_atoms <= 0 {
            return Err("invalid price tick for reference projection".into());
        }
        let price_ranges = [
            i64::try_from({
                let floor = i128::from(coverage.bid_floor);
                floor.div_euclid(tick_atoms) + i128::from(floor.rem_euclid(tick_atoms) != 0)
            })
                .map_err(|_| "reference bid price range overflow")?
                ..=cut.touch.ask_ticks.saturating_sub(1),
            cut.touch.bid_ticks.saturating_add(1)
                ..=i64::try_from(i128::from(coverage.ask_ceiling).div_euclid(tick_atoms))
                    .map_err(|_| "reference ask price range overflow")?,
        ];

        for side in 0..2 {
            let capacity = u64::try_from(capacities[side].max(0))
                .map_err(|_| "reference order capacity overflow")?;
            if capacity == 0 {
                continue;
            }
            let levels = if side == 0 { &cut.book.bids } else { &cut.book.asks };
            let signed_side = if side == 0 { 1 } else { -1 };
            for price_ticks in price_ranges[side].clone() {
                let price_atoms = price_ticks.checked_mul(cut.tick_atoms)
                    .ok_or("reference price atoms overflow")?;
                let displayed_atoms = i128::from(levels.get(&price_atoms).copied().unwrap_or(0));
                let own_atoms = cut.orders.iter()
                    .filter(|order| order.resting && order.price_ticks == price_ticks && order.side == signed_side)
                    .try_fold(0_i128, |sum, order| {
                        let atoms = i128::from(order.remaining_lots)
                            .checked_mul(i128::from(cut.lot_atoms))
                            .ok_or("reference queue quantity overflow")?;
                        sum.checked_add(atoms).ok_or("reference queue quantity overflow")
                    })?;
                let external_atoms = displayed_atoms.checked_sub(own_atoms)
                    .filter(|atoms| *atoms >= 0)
                    .ok_or("Unknown: reference queue depth is inconsistent with Core orders")?;
                let lot_atoms = i128::from(cut.lot_atoms);
                if lot_atoms <= 0 || external_atoms % lot_atoms != 0 {
                    return Err("Unknown: reference queue depth is not an exact lot multiple".into());
                }
                let maximum_ahead = u64::try_from(external_atoms / lot_atoms)
                    .map_err(|_| "reference queue position overflow")?;

                for queue_ahead_lots in 0..=maximum_ahead {
                    for remaining_lots in 1..=capacity {
                        work.charge(1)?;
                        reserve_solver_items::<ReferenceState>(work, 1)?;
                        let state = ReferenceState {
                            inventory_lots,
                            side: Some(side),
                            price_ticks: Some(price_ticks),
                            remaining_lots: Some(remaining_lots),
                            queue_ahead_lots: Some(queue_ahead_lots),
                            command_stage: Some(0),
                        };
                        if !state_to_index.contains_key(&state) {
                            state_to_index.insert(state.clone(), states.len());
                            states.push(state);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Compute reference values using Markov Reward affine operator propagation.
    /// V_n = P^n G + Σ_{k=0}^{n-1} P^k r
    /// Returns ReferenceValue with values at each reference state.
    pub fn compute_reference_values(
        &self,
        review: &InventoryReview,
        cut: &super::select::ControlInputs<'_>,
        input: &KernelInput<'_>,
        constraints: &OperatingConstraints,
        terminal: &TerminalExitEvidence,
        openings_at_t: &BTreeMap<ReferenceState, TerminalOpeningState>,
        work: &mut dyn SolverWork,
    ) -> Result<ReferenceValue> {
        let (states, state_to_index) = self.build_reference_states(review, cut, input, constraints, work)?;
        let n_states = states.len();

        if n_states == 0 {
            return Err("no reference states built".into());
        }

        // Determine number of steps to operating end
        let step_seconds = input.horizon_seconds;
        if !step_seconds.is_finite() || step_seconds <= 0.0 {
            return Err("invalid horizon for reference computation".into());
        }
        let operating_end_ns = cut.operating_end_ns;
        let remaining_ns = operating_end_ns.saturating_sub(input.now_ns);
        if remaining_ns == 0 {
            return Err("Unknown: reference computation starts at or after the operating end".into());
        }
        let step_ns_float = step_seconds * 1e9;
        if !step_ns_float.is_finite() || step_ns_float < 1.0 || step_ns_float > u64::MAX as f64 {
            return Err("reference grid step is outside nanosecond precision".into());
        }
        let step_ns = step_ns_float.round() as u64;
        if step_ns as f64 / 1e9 != step_seconds {
            return Err("reference grid step is not exactly representable in nanoseconds".into());
        }
        let n_steps = usize::try_from(remaining_ns / step_ns)
            .map_err(|_| "reference grid step count overflow")?;
        let remainder_ns = remaining_ns % step_ns;

        // The current cut contains a time-varying Funding schedule. Reusing
        // a single stationary row across a settlement would repeat or omit
        // that cashflow. Until segment-specific cuts are supplied, refuse to
        // publish a value across such a boundary.
        if cut.funding_horizon.is_some_and(|funding| funding.settlements.iter().any(|settlement| {
            settlement.earliest_ns < operating_end_ns && settlement.latest_ns > input.now_ns
        })) {
            return Err("Unknown: reference propagation requires separate operators at Funding boundaries".into());
        }
        if n_steps == 0 && remainder_ns == 0 {
            return Err("reference horizon contains no positive grid step".into());
        }

        terminal.validate(&self.inventory_lattice, operating_end_ns)?;
        reserve_solver_items::<Option<Interval>>(work, n_states)?;
        let terminal_values = states.iter().map(|state| {
            let Some(opening) = openings_at_t.get(state) else {
                return Ok(None);
            };
            if !opening.matches_reference(state, cut.tick_atoms) {
                return Err("terminal condition differs from its reference representative".into());
            }
            terminal.value_at_opening(opening)?
                .map(|value| constraints.score(value)).transpose()
        }).collect::<Result<Vec<_>>>()?;

        let affine_pow = if n_steps > 0 {
            let one_step = self.build_one_step_operator(
                &states, &state_to_index, review, cut, input, constraints, work,
            )?;
            one_step.pow(n_steps, work)?
        } else {
            AffineOperator::identity(n_states, work)?
        };
        let affine = if remainder_ns == 0 {
            affine_pow
        } else {
            let remainder_seconds = remainder_ns as f64 / 1e9;
            let mut remainder_input = input.clone();
            remainder_input.horizon_seconds = remainder_seconds;
            let remainder = self.build_one_step_operator(
                &states,
                &state_to_index,
                review,
                cut,
                &remainder_input,
                constraints,
                work,
            )?;
            affine_pow.compose(&remainder, work)?
        };
        let propagated = affine.apply(&terminal_values, work)?;

        Ok(ReferenceValue {
            values: propagated,
            states,
            operating_end_ns,
            step_seconds,
        })
    }

    /// Build the one-step affine operator from the K3 joint economic kernel.
    /// Returns (P, r) where P[i][j] = transition probability from state i to state j,
    /// and r[i] = expected reward at state i.
    fn build_one_step_operator(
        &self,
        states: &[ReferenceState],
        state_to_index: &BTreeMap<ReferenceState, usize>,
        review: &InventoryReview,
        cut: &super::select::ControlInputs<'_>,
        input: &KernelInput<'_>,
        constraints: &OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<AffineOperator> {
        let n = states.len();
        let matrix_items = n.checked_mul(n).ok_or("reference transition matrix size overflow")?;
        work.charge(matrix_items)?;
        reserve_solver_buffers(work, &[
            (matrix_items, std::mem::size_of::<Interval>()),
            (n, std::mem::size_of::<Interval>()),
        ])?;
        let mut transition = vec![vec![Interval::point(0.0); n]; n];
        let mut reward = vec![Interval::point(0.0); n];

        for (i, state) in states.iter().enumerate() {
            let joint_state = self.reference_state_to_joint_state(state, cut, input)?;
            let duration_ns_float = input.horizon_seconds * 1e9;
            if !duration_ns_float.is_finite() || duration_ns_float < 1.0 || duration_ns_float > u64::MAX as f64 {
                return Err("reference row horizon is outside nanosecond precision".into());
            }
            let duration_ns = duration_ns_float.round() as u64;
            if duration_ns as f64 / 1e9 != input.horizon_seconds {
                return Err("reference row horizon is not exactly representable in nanoseconds".into());
            }
            let review_end_ns = input.now_ns.checked_add(duration_ns)
                .filter(|&end| end <= cut.operating_end_ns)
                .ok_or("Unknown: reference row exceeds the operating end")?;
            // A2 interface (#407): `ReferenceState` has no representative
            // market-condition axis yet, so every row still starts from the
            // cut's own condition. The kernel takes the condition explicitly;
            // replacing this with the published representative conditions
            // and their projection weights is A2's open work.
            let condition = cut_market_condition(cut, input)?;
            let terminal_law = review.economic_reference_review_from(
                cut,
                input,
                joint_state,
                &condition,
                super::kernel::joint_fill::ReviewBoundary { scheduled_ns: review_end_ns },
                &mut super::kernel::EconomicPublicPartitions::default(),
                work,
            )?;
            let (transitions, state_reward) = self.extract_transitions_and_reward(
                &terminal_law,
                state_to_index,
                constraints,
                review_end_ns,
                work,
            )?;

            for (j, prob) in transitions {
                if prob.upper > 0.0 {
                    transition[i][j] = transition[i][j].add(prob)?.probability()?;
                }
            }
            reward[i] = state_reward;
        }

        let operator = AffineOperator {
            transition,
            reward,
            state_count: n,
        };
        operator.validate()?;
        Ok(operator)
    }

    /// Convert ReferenceState to joint_fill::State for kernel evaluation
    fn reference_state_to_joint_state(
        &self,
        state: &ReferenceState,
        cut: &super::select::ControlInputs<'_>,
        input: &KernelInput<'_>,
    ) -> Result<super::kernel::joint_fill::State> {
        // Build a joint state matching the reference state
        let mut joint_state = super::kernel::joint_fill::State {
            market: 0,
            economic_bbo_atoms: cut.economic_bbo.map(|quote| [quote.bid, quote.ask]),
            touch_lots: [None; 2],
            official_mark_exact_atoms: Some(cut.official_mark.exact_atoms()?),
            time: input.now_ns,
            orders: [None, None],
            pending: [None, None],
            deferred: [None, None],
            awaiting_receipt: [None, None],
            sent_ns: [None, None],
            unreported: [None; 2],
            fills: [0, 0],
            inventory: state.inventory_lots,
            booked_funding: None,
            trading_cash_change: super::kernel::joint_fill::TradingCashChange::default(),
        };

        match (state.side, state.price_ticks, state.remaining_lots, state.queue_ahead_lots, state.command_stage) {
            (None, None, None, None, None) => {}
            (Some(side), Some(price_ticks), Some(remaining), Some(queue_ahead), Some(0)) if side < 2 && remaining > 0 => {
                joint_state.orders[side] = Some(super::kernel::joint_fill::Order {
                    key: crate::joint::control::OrderKey { id: cut.next_order_id, generation: 0 },
                    price_ticks,
                    ahead: queue_ahead,
                    remaining,
                });
            }
            _ => return Err("Unknown: reference state omits queue or command support required by the kernel".into()),
        }

        Ok(joint_state)
    }

    /// Extract transitions and reward from terminal law
    fn extract_transitions_and_reward(
        &self,
        terminal_law: &super::kernel::joint_fill::TerminalLaw,
        state_to_index: &BTreeMap<ReferenceState, usize>,
        constraints: &OperatingConstraints,
        review_end_ns: u64,
        work: &mut dyn SolverWork,
    ) -> Result<(Vec<(usize, Interval)>, Interval)> {
        let successors = terminal_law.reference_successors(review_end_ns, work)?;
        reserve_solver_items::<(usize, Interval)>(work, successors.len())?;
        let mut transitions = Vec::with_capacity(successors.len());
        for (state, probability) in successors {
            if state.time != review_end_ns || probability.lower < 0.0 || probability.upper > 1.0 {
                return Err("Unknown: reference kernel returned an invalid boundary successor".into());
            }
            let ref_state = self.terminal_state_to_reference_state(&state)?;
            let idx = state_to_index.get(&ref_state)
                .copied()
                .ok_or("Unknown: reference successor is outside the published projection")?;
            if probability.upper > 0.0 {
                transitions.push((idx, probability));
            }
        }

        let economics = terminal_law.economics()
            .ok_or("Unknown: reference row has no K3 economic result")?;
        let reward = constraints.score(economics)?;
        Ok((transitions, reward))
    }

    /// Convert TerminalLaw State to ReferenceState
    fn terminal_state_to_reference_state(
        &self,
        state: &super::kernel::joint_fill::State,
    ) -> Result<ReferenceState> {
        if state.market != 0 || state.booked_funding.is_some() {
            return Err("Unknown: reference projection lacks a market or Funding state coordinate".into());
        }
        if state.orders[0].is_some() && state.orders[1].is_some()
            || state.pending != [None; 2]
            || state.deferred != [None; 2]
            || state.awaiting_receipt != [None; 2]
        {
            return Err("Unknown: reference projection cannot represent both sides or command obligations".into());
        }
        let (side, price_ticks, remaining_lots, command_stage) = if let Some(order) = state.orders[0] {
            (Some(0), Some(order.price_ticks), Some(order.remaining), Some(0))
        } else if let Some(order) = state.orders[1] {
            (Some(1), Some(order.price_ticks), Some(order.remaining), Some(0))
        } else {
            (None, None, None, None)
        };

        Ok(ReferenceState {
            inventory_lots: state.inventory,
            side,
            price_ticks,
            remaining_lots,
            queue_ahead_lots: state.orders.iter().flatten().next().map(|order| order.ahead),
            command_stage,
        })
    }
}

/// The cut's own market condition in the representative-condition form the
/// kernel reads (see the A2 note at its use).
fn cut_market_condition(
    cut: &super::select::ControlInputs<'_>,
    input: &KernelInput<'_>,
) -> Result<super::kernel::RepresentativeCondition> {
    let quote = cut.economic_bbo.ok_or("Unknown: reference row has no economic BBO")?;
    if cut.tick_atoms <= 0 || quote.bid % cut.tick_atoms != 0 || quote.ask % cut.tick_atoms != 0 {
        return Err("Unknown: reference economic BBO is off the tick grid".into());
    }
    Ok(super::kernel::RepresentativeCondition {
        economic_bbo_ticks: [quote.bid / cut.tick_atoms, quote.ask / cut.tick_atoms],
        touch_atoms: Some([quote.bid_quantity, quote.ask_quantity]),
        official_mark_exact_atoms: cut.official_mark.exact_atoms()?,
        memory: input.memory_h.iter().flatten().copied().map(Interval::point).collect(),
        features: input.features.iter().copied().map(Interval::point).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn affine_power_matches_stepwise_markov_reward_propagation() {
        // P = [[1/2, 1/2], [0, 1]], r = [1, 2], G = [0, 10].
        // Three direct updates give [13, 16].
        let one_step = AffineOperator {
            transition: vec![
                vec![Interval::point(0.5), Interval::point(0.5)],
                vec![Interval::point(0.0), Interval::point(1.0)],
            ],
            reward: vec![Interval::point(1.0), Interval::point(2.0)],
            state_count: 2,
        };
        let mut work = 10_000usize;
        let terminal = vec![Some(Interval::point(0.0)), Some(Interval::point(10.0))];
        let mut stepwise = terminal.clone();
        for _ in 0..3 {
            stepwise = one_step.apply(&stepwise, &mut work).unwrap();
        }

        let powered = one_step.pow(3, &mut work).unwrap().apply(&terminal, &mut work).unwrap();

        for (actual, expected) in powered.iter().zip([13.0, 16.0]) {
            assert!(actual.unwrap().contains(expected));
        }
        for (repeated, expected) in stepwise.iter().zip([13.0, 16.0]) {
            assert!(repeated.unwrap().contains(expected));
        }
    }

    #[test]
    fn affine_operator_rejects_unaccounted_transition_mass() {
        let operator = AffineOperator {
            transition: vec![
                vec![Interval::point(0.4), Interval::point(0.4)],
                vec![Interval::point(0.0), Interval::point(1.0)],
            ],
            reward: vec![Interval::point(0.0); 2],
            state_count: 2,
        };

        assert_eq!(operator.validate().unwrap_err().to_string(),
            "affine transition row does not enclose unit mass");
    }

    #[test]
    fn affine_composition_encloses_a_deterministic_successor() {
        let half = Interval::point(0.5);
        let to_either = AffineOperator {
            transition: vec![vec![half, half]; 2],
            reward: vec![Interval::point(0.0); 2],
            state_count: 2,
        };
        let to_first = AffineOperator {
            transition: vec![vec![Interval::point(1.0), Interval::point(0.0)]; 2],
            reward: vec![Interval::point(0.0); 2],
            state_count: 2,
        };

        let composed = to_either.compose(&to_first, &mut 100).unwrap();
        for row in composed.transition {
            assert_eq!(row[0].upper, 1.0);
            assert!(row[0].contains(1.0));
            assert_eq!(row[1], Interval::point(0.0));
        }
    }
}
