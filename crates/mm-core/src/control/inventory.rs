use super::interval::Interval;
use crate::Result;
use serde::{Deserialize, Serialize};

/// Why a solver budget refused: its work (or its deadline) ran out, or a
/// buffer was not admitted (the host's memory admission, or the allocator
/// itself after admission).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ResourceRefusal {
    Work,
    Memory,
}

/// The refusals a budget has given: how many, how many of them a caller
/// has recovered from (`SolverWork::recovered`), and the last one's cause.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Refusals {
    pub count: u64,
    pub handled: u64,
    pub last: Option<ResourceRefusal>,
}

impl Refusals {
    /// The cause of a refusal given after `before` was read and after the
    /// last recovery, if any. A recovery marks every refusal so far
    /// (`recover`), so the refusals still to classify are those numbered
    /// above both `before.count` and `handled` — whatever was pending when
    /// `before` was read.
    pub fn since(self, before: Refusals) -> Option<ResourceRefusal> {
        if self.count > self.handled.max(before.count) { self.last } else { None }
    }

    fn record(&mut self, refusal: ResourceRefusal) {
        self.count = self.count.saturating_add(1);
        self.last = Some(refusal);
    }

    fn recover(&mut self) {
        self.handled = self.count;
    }
}

/// Operation limits and host-aware admission for rebuildable solver buffers.
/// Plain work counters remain usable by independent numerical callers.
///
/// A budget counts the refusals it gives (`refusals`). A caller reads the
/// count before a call and, when the call fails, tells a solve that ran out
/// of resources from one that failed on its law by whether a refusal was
/// given since and not recovered from (`refused_since`) — never by the
/// error's text. A caller that catches a refusal and carries on (a
/// partial result, a fallback, a search that ends) marks it recovered
/// (`recovered`), so a later error of the same compound call is classified
/// by its own cause and not by the refusal already dealt with.
pub trait SolverWork {
    fn remaining(&self) -> usize;
    fn charge(&mut self, amount: usize) -> Result<()>;
    fn reserve(&mut self, additional_bytes: usize) -> Result<()>;
    /// Admit memory only, whatever the time: for work that publishes what
    /// it has when its time ends.
    fn reserve_memory(&mut self, additional_bytes: usize) -> Result<()> { self.reserve(additional_bytes) }
    /// Wall time left before the deadline, when the budget has one.
    fn time_left(&self) -> Option<std::time::Duration> { None }
    /// Measured memory the host can still admit to solvers now
    /// (headroom less admissions not yet observed), when the budget reads
    /// one; None: no reading, no memory projection.
    fn memory_left(&self) -> Option<u64> { None }
    /// Bytes admitted through this budget so far.
    fn admitted(&self) -> u64 { 0 }
    fn elapsed(&self) -> std::time::Duration { std::time::Duration::ZERO }
    /// The refusals this budget has given.
    fn refusals(&self) -> Refusals;
    /// Record a refusal given outside the budget's own admissions (an
    /// admitted buffer the allocator could not provide).
    fn refuse(&mut self, refusal: ResourceRefusal);
    /// The refusals given so far have been dealt with by the caller.
    fn recovered(&mut self);
    /// Whether a refusal was given since `before` (`refusals`) was read and
    /// not recovered from.
    fn refused_since(&self, before: Refusals) -> bool {
        self.refusals().since(before).is_some()
    }
}

/// An admitted buffer the allocator could not provide: recorded on `work`
/// as a memory refusal, with the caller's message.
pub(crate) fn allocation_refused(work: &mut dyn SolverWork, message: &str) -> String {
    work.refuse(ResourceRefusal::Memory);
    message.to_string()
}

/// CPU time the calling thread has consumed (`CLOCK_THREAD_CPUTIME_ID`):
/// what a stage of a solve needed, apart from the time it waited for the
/// host or for the foreground (final design §7: CPU and steal measured
/// apart).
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

/// A plain work counter, for unbounded budgets and numerical callers that
/// never classify a failure: it has no room to count refusals and reports
/// none. A finite budget whose exhaustion a caller classifies is
/// `WorkUnits` (or `ResourceLimitedWork`).
impl SolverWork for usize {
    fn remaining(&self) -> usize { *self }
    fn charge(&mut self, amount: usize) -> Result<()> {
        *self = self.checked_sub(amount).ok_or("inventory solver budget exhausted")?;
        Ok(())
    }
    fn reserve(&mut self, _additional_bytes: usize) -> Result<()> { Ok(()) }
    fn refusals(&self) -> Refusals { Refusals::default() }
    fn refuse(&mut self, _refusal: ResourceRefusal) {}
    fn recovered(&mut self) {}
}

/// A finite work count that counts its refusals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkUnits {
    remaining: usize,
    refused: Refusals,
}

impl WorkUnits {
    pub fn new(units: usize) -> Self {
        Self { remaining: units, refused: Refusals::default() }
    }
}

impl SolverWork for WorkUnits {
    fn remaining(&self) -> usize { self.remaining }
    fn charge(&mut self, amount: usize) -> Result<()> {
        let charged = self.remaining.charge(amount);
        if charged.is_err() {
            self.refuse(ResourceRefusal::Work);
        }
        charged
    }
    fn reserve(&mut self, _additional_bytes: usize) -> Result<()> { Ok(()) }
    fn refusals(&self) -> Refusals { self.refused }
    fn refuse(&mut self, refusal: ResourceRefusal) { self.refused.record(refusal); }
    fn recovered(&mut self) { self.refused.recover(); }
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
    /// Bytes admitted so far (`reserve_memory`) and the largest single
    /// admission. Buffers are rebuildable and not handed back, so the sum
    /// bounds the solve's peak live solver memory from above.
    admitted_bytes: u64,
    largest_admission: u64,
    /// The refusals given (`SolverWork::refusals`).
    refused: Refusals,
    /// The host's current unreserved solver headroom (`memory_left`).
    headroom: Option<fn() -> Option<u64>>,
}

impl ResourceLimitedWork {
    /// Absolute applicability deadline. Candidate search accounts for its
    /// measured cost and installation rechecks the actual cut.
    pub fn budget(from_ns: u64, until_ns: u64) -> std::time::Duration {
        std::time::Duration::from_nanos(until_ns.saturating_sub(from_ns))
    }

    pub fn new(maximum: usize, check: fn(usize) -> Result<()>, started: std::time::Instant, duration: std::time::Duration) -> Result<Self> {
        let deadline = started.checked_add(duration).ok_or("solver time budget overflow")?;
        Ok(Self {
            remaining: maximum, deadline, check, started, charged: 0, next_read: 0, last_read: None,
            admitted_bytes: 0, largest_admission: 0, refused: Refusals::default(), headroom: None,
        })
    }

    /// Read the host's unreserved solver headroom (`SolverWork::memory_left`).
    pub fn with_headroom(mut self, headroom: fn() -> Option<u64>) -> Self {
        self.headroom = Some(headroom);
        self
    }

    /// Count `units` of work and read the deadline when it is due.
    fn clock(&mut self, units: usize) -> Result<()> {
        self.charged = self.charged.saturating_add(u64::try_from(units).unwrap_or(u64::MAX));
        if self.charged < self.next_read {
            return Ok(());
        }
        let now = std::time::Instant::now();
        if now >= self.deadline {
            self.refuse(ResourceRefusal::Work);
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
        let checked = self.check_time();
        if checked.is_err() {
            self.refuse(ResourceRefusal::Work);
        }
        checked
    }

    /// Bytes admitted through this budget so far: an upper bound of the
    /// solve's peak reserved solver memory (the host divides it by the published
    /// table's states for the measured b_state of §7, d_mem = ⌊B/b_state⌋).
    pub fn admitted_bytes(&self) -> u64 {
        self.admitted_bytes
    }

    /// The largest single admission so far, in bytes.
    pub fn largest_admission(&self) -> u64 {
        self.largest_admission
    }

    fn check_time(&self) -> Result<()> {
        if std::time::Instant::now() >= self.deadline {
            return Err("Unknown: inventory solver resource admission stopped: publication deadline".into());
        }
        Ok(())
    }
}

impl SolverWork for ResourceLimitedWork {
    fn elapsed(&self) -> std::time::Duration { self.started.elapsed() }
    fn memory_left(&self) -> Option<u64> { self.headroom.and_then(|headroom| headroom()) }
    fn admitted(&self) -> u64 { self.admitted_bytes }
    fn time_left(&self) -> Option<std::time::Duration> {
        Some(self.deadline.saturating_duration_since(std::time::Instant::now()))
    }
    fn remaining(&self) -> usize { self.remaining }
    fn charge(&mut self, amount: usize) -> Result<()> {
        self.clock(amount)?;
        let charged = self.remaining.charge(amount);
        if charged.is_err() {
            self.refuse(ResourceRefusal::Work);
        }
        charged
    }
    fn reserve(&mut self, additional_bytes: usize) -> Result<()> {
        self.clock(1)?;
        self.reserve_memory(additional_bytes)
    }
    fn reserve_memory(&mut self, additional_bytes: usize) -> Result<()> {
        // Finishing a partially built sparse generator and propagating its
        // Unknown frontier is safety bookkeeping after the solve deadline.
        // Memory admission remains mandatory; only the expired time check is
        // intentionally absent from this method.
        if let Err(reason) = (self.check)(additional_bytes) {
            self.refuse(ResourceRefusal::Memory);
            return Err(format!("Unknown: inventory solver resource admission stopped: {reason} ({additional_bytes} bytes)"));
        }
        let bytes = u64::try_from(additional_bytes).unwrap_or(u64::MAX);
        self.admitted_bytes = self.admitted_bytes.saturating_add(bytes);
        self.largest_admission = self.largest_admission.max(bytes);
        Ok(())
    }
    fn refusals(&self) -> Refusals {
        self.refused
    }
    fn refuse(&mut self, refusal: ResourceRefusal) {
        self.refused.record(refusal);
    }
    fn recovered(&mut self) {
        self.refused.recover();
    }
}

/// Heap bytes of a Vec's buffer, exact: its capacity times the element
/// size (the elements' own heap is the caller's to add).
pub(crate) fn vec_heap<T>(vector: &Vec<T>) -> u64 {
    u64::try_from(vector.capacity().saturating_mul(std::mem::size_of::<T>())).unwrap_or(u64::MAX)
}

/// Heap bytes of a String's buffer, exact.
pub(crate) fn string_heap(text: &String) -> u64 {
    u64::try_from(text.capacity()).unwrap_or(u64::MAX)
}

/// An upper bound on a BTreeMap's node allocations (a B-tree's node count
/// is not observable from its length, so no exact figure exists). The
/// standard B-tree keeps at most 11 entries per node and at least 5 in
/// every node but the root, so it has at most ⌊len/5⌋ + 1 nodes; each is
/// at most an internal node: 11 keys, 11 values, 12 child pointers and its
/// header (parent pointer, index and length). The entries' own heap is the
/// caller's to add.
pub(crate) fn btree_heap<K, V>(map: &std::collections::BTreeMap<K, V>) -> u64 {
    if map.is_empty() {
        return 0;
    }
    let node = 11 * (std::mem::size_of::<K>() + std::mem::size_of::<V>())
        + 12 * std::mem::size_of::<usize>() + std::mem::size_of::<usize>() + 2 * std::mem::size_of::<u16>();
    let nodes = map.len() / 5 + 1;
    u64::try_from(nodes.saturating_mul(node)).unwrap_or(u64::MAX)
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
}

#[cfg(test)]
mod reservation_tests {
    use super::*;

    fn admit(_: usize) -> Result<()> {
        Ok(())
    }

    fn refuse(_: usize) -> Result<()> {
        Err("no headroom".into())
    }

    /// Admitted bytes add up and the largest admission is kept; a refused
    /// admission counts nothing.
    #[test]
    fn admitted_bytes_are_counted() {
        let start = std::time::Instant::now();
        let hour = std::time::Duration::from_secs(3600);
        let mut work = ResourceLimitedWork::new(usize::MAX, admit, start, hour).unwrap();
        work.reserve_memory(100).unwrap();
        work.reserve_memory(300).unwrap();
        work.reserve(50).unwrap();
        assert_eq!((work.admitted_bytes(), work.largest_admission()), (450, 300));
        let mut refused = ResourceLimitedWork::new(usize::MAX, refuse, start, hour).unwrap();
        assert!(refused.reserve_memory(100).is_err());
        assert_eq!(refused.admitted_bytes(), 0);
    }

    /// Vec and String buffers count their capacity exactly; a B-tree's
    /// bound covers at least its payload and grows with its length.
    #[test]
    fn heap_accounting_counts_capacities_and_bounds_trees() {
        let mut vector: Vec<f64> = Vec::with_capacity(10);
        vector.push(1.0);
        assert_eq!(vec_heap(&vector), 80);
        assert_eq!(string_heap(&String::with_capacity(7)), 7);
        let mut map = std::collections::BTreeMap::new();
        assert_eq!(btree_heap(&map), 0);
        for key in 0..100u64 {
            map.insert(key, key as f64);
        }
        let payload = 100 * (std::mem::size_of::<u64>() + std::mem::size_of::<f64>()) as u64;
        assert!(btree_heap(&map) >= payload);
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;

    /// A compound call that recovers from a memory refusal (a fallback)
    /// and then fails on its law: the failure is the law's, not a resource
    /// stop. A refusal after the recovery is classified as one again.
    #[test]
    fn a_recovered_refusal_does_not_classify_a_later_error() {
        let mut work = WorkUnits::new(10);
        let before = work.refusals();
        work.refuse(ResourceRefusal::Memory);
        assert!(work.refused_since(before));
        work.recovered();
        // The compound call goes on and fails on its law.
        assert!(!work.refused_since(before));
        assert!(work.charge(11).is_err());
        assert_eq!(work.refusals().since(before), Some(ResourceRefusal::Work));
        // A refusal read before is not undone by a later caller's read.
        let inner = work.refusals();
        assert!(!work.refused_since(inner));
        assert!(work.refused_since(before));
    }

    /// The review's counterexample: one refusal pending when the outer
    /// caller reads `before`; inside its call a refusal is recovered from
    /// (handled catches up with every refusal so far), then a real one
    /// leaves as an Err. The outer caller sees it as a resource refusal.
    #[test]
    fn a_refusal_pending_at_the_read_does_not_hide_a_later_one() {
        let mut work = WorkUnits::new(10);
        work.refuse(ResourceRefusal::Work);
        let before = work.refusals();
        work.refuse(ResourceRefusal::Memory);
        work.recovered();
        assert!(!work.refused_since(before));
        work.refuse(ResourceRefusal::Memory);
        assert_eq!(work.refusals().since(before), Some(ResourceRefusal::Memory));
    }
}
