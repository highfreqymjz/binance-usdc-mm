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
    /// Outstanding reservations. A nested scratch release must not be
    /// counted a second time by the enclosing owner.
    fn held_bytes(&self) -> u64 { 0 }
    /// Return temporary admissions after their final owner drops.
    fn release_scratch(&mut self, _bytes: u64) {}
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
/// Returns None when the thread CPU clock cannot be read.
pub fn thread_cpu_ns() -> Option<u64> {
    // SAFETY: time is a valid out-pointer for the duration of the call.
    let time = unsafe {
        let mut time: libc::timespec = std::mem::zeroed();
        (libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) == 0).then_some(time)
    }?;
    u64::try_from(time.tv_sec).ok()?.checked_mul(1_000_000_000)?
        .checked_add(u64::try_from(time.tv_nsec).ok()?)
}

/// A plain work counter, for unbounded budgets and numerical callers that
/// never classify a failure: it has no room to count refusals and reports
/// none. A finite budget whose exhaustion a caller classifies is
/// `ResourceLimitedWork`.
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
    release: Option<fn(u64)>,
    /// Cumulative admissions, including scratch already returned to the host.
    admitted_bytes: u64,
    held_bytes: u64,
    peak_bytes: u64,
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
            release: None, admitted_bytes: 0, held_bytes: 0, peak_bytes: 0, largest_admission: 0, refused: Refusals::default(), headroom: None,
        })
    }

    /// Pair this solver's admission callback with its scratch release.
    pub fn with_scratch_release(mut self, release: fn(u64)) -> Self {
        self.release = Some(release);
        self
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

    /// High water of simultaneously reserved buffers, distinct from RSS.
    pub fn peak_bytes(&self) -> u64 { self.peak_bytes }

    /// Allocation traffic including returned scratch.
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
    fn held_bytes(&self) -> u64 { self.held_bytes }
    fn release_scratch(&mut self, bytes: u64) {
        if bytes == 0 { return; }
        let Some(left) = self.held_bytes.checked_sub(bytes) else {
            debug_assert!(false, "solver scratch exceeds outstanding admission");
            return;
        };
        self.held_bytes = left;
        if let Some(release) = self.release { release(bytes); }
    }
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
        // A large batched work charge can move the next sampled
        // check far past an expensive allocation. Recheck the actual
        // deadline before growing the workspace. Final bookkeeping
        // retains its explicit memory-only path.
        self.check_time().inspect_err(|_| self.refuse(ResourceRefusal::Work))?;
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
        self.held_bytes = self.held_bytes.saturating_add(bytes);
        self.peak_bytes = self.peak_bytes.max(self.held_bytes);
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

/// Use only around a computation whose only escaping allocations are
/// in its return value (never around writes into a cache). Inner scopes
/// have already released their temporaries before the outer measurement.
pub(crate) fn with_workspace<T>(
    work: &mut dyn SolverWork, retained: impl FnOnce(&T) -> u64,
    compute: impl FnOnce(&mut dyn SolverWork) -> Result<T>,
) -> Result<T> {
    let before = work.held_bytes();
    let result = compute(work);
    let output = result.as_ref().map_or(0, retained);
    let reserved = work.held_bytes().saturating_sub(before);
    // Some in-place transformations retain input storage admitted
    // before this scope. Only this scope's own debits can be returned.
    work.release_scratch(reserved.saturating_sub(output));
    result
}

/// Heap bytes of a Vec's buffer, exact: its capacity times the element
/// size (the elements' own heap is the caller's to add).
pub(crate) fn vec_heap<T>(vector: &Vec<T>) -> u64 {
    u64::try_from(vector.capacity().saturating_mul(std::mem::size_of::<T>())).unwrap_or(u64::MAX)
}

/// Release only a uniquely owned vector whose full capacity was
/// admitted to this solver. Nested allocations have separate owners.
pub(crate) fn drop_buffer<T>(work: &mut dyn SolverWork, buffer: Vec<T>) {
    let held = vec_heap(&buffer);
    drop(buffer);
    work.release_scratch(held);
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
    tree_bytes::<K, V>(map.len())
}

pub fn tree_bytes<K, V>(len: usize) -> u64 {
    if len == 0 {
        return 0;
    }
    // Include padding between the header, the two element arrays
    // and the child array, including the final alignment of the node.
    let alignment = align_of::<K>().max(align_of::<V>()).max(align_of::<usize>());
    let padded = |size: usize| size.checked_next_multiple_of(alignment).unwrap_or(usize::MAX);
    let node = padded(size_of::<usize>() + 2 * size_of::<u16>())
        .saturating_add(padded(11usize.saturating_mul(size_of::<K>())))
        .saturating_add(padded(11usize.saturating_mul(size_of::<V>())))
        .saturating_add(padded(12 * size_of::<usize>()));
    let nodes = len / 5 + 1;
    u64::try_from(nodes.saturating_mul(node)).unwrap_or(u64::MAX)
}

pub(crate) fn reserve_tree_entry<K, V>(work: &mut dyn SolverWork, map: &std::collections::BTreeMap<K, V>) -> Result<()> {
    let len = map.len().checked_add(1).ok_or("tree size overflow")?;
    let extra = tree_bytes::<K, V>(len) - btree_heap(map);
    if extra == 0 {
        return Ok(());
    }
    work.reserve(usize::try_from(extra).map_err(|_| "tree allocation overflow")?)
}

/// Grow a buffer whose whole capacity is already charged to this work.
/// The allocator may hold both allocations until the copy finishes.
pub(crate) fn grow_buffer<T>(
    work: &mut dyn SolverWork, buffer: &mut Vec<T>, capacity: usize, reason: &str,
) -> Result<()> {
    grow_buffer_inner(work, buffer, capacity, reason, false)
}

/// Only final Unbuilt row bookkeeping may bypass the clock.
pub(crate) fn grow_buffer_inner<T>(
    work: &mut dyn SolverWork, buffer: &mut Vec<T>, capacity: usize, reason: &str, finishing: bool,
) -> Result<()> {
    if capacity <= buffer.capacity() { return Ok(()); }
    let previous = vec_heap(buffer);
    let requested = capacity.checked_mul(size_of::<T>()).ok_or("solver buffer size overflow")?;
    if finishing { work.reserve_memory(requested)?; } else { work.reserve(requested)?; }
    if buffer.try_reserve_exact(capacity - buffer.len()).is_err() {
        work.release_scratch(requested as u64);
        return Err(allocation_refused(work, reason));
    }
    work.release_scratch(previous);
    Ok(())
}

/// Admit a push without giving Vec a second, implicit growth policy.
pub(crate) fn reserve_push<T>(work: &mut dyn SolverWork, buffer: &mut Vec<T>, reason: &str) -> Result<()> {
    if buffer.len() < buffer.capacity() { return Ok(()); }
    let capacity = buffer.len().checked_mul(2).ok_or("solver capacity overflow")?.max(1);
    grow_buffer(work, buffer, capacity, reason)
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

/// Validate the solver budget settings.
pub fn validate_solver_budget(maximum_work: usize) -> Result<()> {
    if maximum_work == 0 {
        return Err("invalid inventory solver budget".into());
    }
    Ok(())
}

/// A settlement window with a frozen reference jump at its latest endpoint.
/// `cash` is the signed evidence's settlement cash per inventory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryFunding {
    pub settlement_ms: u64,
    pub earliest_ns: u64,
    pub earliest_remaining_seconds: f64,
    pub settlement_ns: u64,
    pub remaining_seconds: f64,
    pub cash: std::sync::Arc<crate::facts::SettlementCash>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryBoundary {
    /// Funded signed inventory domain in lots. Terminal values live in the conditional exit evidence.
    pub inventory_lattice: std::ops::RangeInclusive<i64>,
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
        validate_solver_budget(self.maximum_solver_work)?;
        if self.inventory_lattice.is_empty() {
            return Err("empty inventory boundary".into());
        }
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
            {
                return Err("invalid inventory Funding schedule".into());
            }
            funding.cash.validate()?;
            previous = Some(funding);
        }
        Ok(())
    }
}
