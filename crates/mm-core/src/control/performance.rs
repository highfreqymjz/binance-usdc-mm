//! Counts actual solver entry points, including work that fails or is interrupted.
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

#[repr(usize)]
pub(crate) enum Operation {
    MatrixFactor,
    MatrixSolve,
    QueueContinuation,
    QuotaIntegration,
    InventoryReference,
}

const OPERATIONS: usize = Operation::InventoryReference as usize + 1;
static ALL: [AtomicU64; OPERATIONS] = [const { AtomicU64::new(0) }; OPERATIONS];
static FOREGROUND: [AtomicU64; OPERATIONS] = [const { AtomicU64::new(0) }; OPERATIONS];
thread_local! { static IS_FOREGROUND: Cell<bool> = const { Cell::new(false) }; }

/// Marks a current thread as foreground for the lifetime of this guard.
#[must_use]
pub struct Foreground(bool, std::marker::PhantomData<*mut ()>);

impl Foreground {
    pub fn enter() -> Self {
        Self(IS_FOREGROUND.with(|flag| flag.replace(true)), std::marker::PhantomData)
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        let _ = IS_FOREGROUND.try_with(|flag| flag.set(self.0));
    }
}

pub(crate) fn note(operation: Operation) {
    let index = operation as usize;
    ALL[index].fetch_add(1, Ordering::Relaxed);
    if IS_FOREGROUND.with(Cell::get) {
        FOREGROUND[index].fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy)]
pub struct SolverCounters {
    all: [u64; OPERATIONS],
    foreground: [u64; OPERATIONS],
}

impl SolverCounters {
    pub fn read() -> Self {
        Self {
            all: std::array::from_fn(|index| ALL[index].load(Ordering::Relaxed)),
            foreground: std::array::from_fn(|index| FOREGROUND[index].load(Ordering::Relaxed)),
        }
    }

    pub fn record_delta(self, previous: Self, fields: &mut Vec<(&'static str, i128)>) {
        for (index, (all, foreground)) in [
            ("matrix_factors", "foreground_matrix_factors"),
            ("matrix_solves", "foreground_matrix_solves"),
            ("queue_continuation_solves", "foreground_queue_continuation_solves"),
            ("quota_integrations", "foreground_quota_integrations"),
            ("inventory_reference_solves", "foreground_inventory_reference_solves"),
        ].into_iter().enumerate() {
            fields.push((all, i128::from(self.all[index].saturating_sub(previous.all[index]))));
            fields.push((foreground, i128::from(self.foreground[index].saturating_sub(previous.foreground[index]))));
        }
    }
}
