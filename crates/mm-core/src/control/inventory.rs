use crate::Result;
use serde::{Deserialize, Serialize};

/// Both live admission and send-time revalidation account for work.
pub(crate) trait SolverWork {
    fn charge(&mut self, amount: usize) -> Result<()>;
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

impl SolverWork for usize {
    fn charge(&mut self, amount: usize) -> Result<()> {
        *self = self.checked_sub(amount).ok_or("inventory solver budget exhausted")?;
        Ok(())
    }
}

/// Shared work, deadline and memory limits for a single cut.
pub struct ResourceLimitedWork {
    remaining: usize,
    deadline: std::time::Instant,
    check: fn(usize) -> Result<()>,
    /// Admissions stay reserved for the entire solve.
    peak_bytes: u64,
}

impl ResourceLimitedWork {
    pub fn new(maximum: usize, check: fn(usize) -> Result<()>, started: std::time::Instant, duration: std::time::Duration) -> Result<Self> {
        let deadline = started.checked_add(duration).ok_or("solver time budget overflow")?;
        Ok(Self {
            remaining: maximum, deadline, check, peak_bytes: 0,
        })
    }

    pub(crate) fn expired(&self) -> bool {
        std::time::Instant::now() >= self.deadline
    }

    pub fn peak_bytes(&self) -> u64 { self.peak_bytes }

    pub(crate) fn reserve_memory(&mut self, additional_bytes: usize) -> Result<()> {
        if let Err(reason) = (self.check)(additional_bytes) {
            return Err(format!("Unknown: inventory solver resource admission stopped: {reason} ({additional_bytes} bytes)"));
        }
        let bytes = u64::try_from(additional_bytes).unwrap_or(u64::MAX);
        self.peak_bytes = self.peak_bytes.saturating_add(bytes);
        Ok(())
    }
}

impl SolverWork for ResourceLimitedWork {
    fn charge(&mut self, amount: usize) -> Result<()> {
        if self.expired() {
            return Err("Unknown: inventory solver resource admission stopped: publication deadline".into());
        }
        self.remaining.charge(amount)
    }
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
