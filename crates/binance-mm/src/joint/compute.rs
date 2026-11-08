//! Lexically scoped synchronous-worker computation budget. Nested numerical
//! routines share one deadline and operation counter; a new loop cannot reset it.
//! Offline calls outside a scope still obey their explicit numerical budgets.
use binance_protocol::Result;
use std::{
    cell::RefCell,
    marker::PhantomData,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub const DEADLINE: &str = "computation deadline reached";
pub const OPERATIONS: &str = "computation operation budget reached";
pub const CANCELLED: &str = "computation cancelled";
pub fn is_stop(error: &str) -> bool {
    matches!(
        error,
        DEADLINE
            | OPERATIONS
            | CANCELLED
            | "protocol prefix support exceeds state budget"
            | "joint bridge event budget exhausted"
            | "warm-up history capacity exhausted"
            | "thinning event budget exhausted"
            | "continuation event budget exhausted with unresolved exposure"
            | "unresolved exit/command beyond continuation support"
            | "forecast left calibrated support"
    )
}
#[derive(Clone, Debug)]
pub struct Work {
    deadline: Option<Instant>,
    remaining: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
}
thread_local! {static SCOPES:RefCell<Vec<Work>>=const {RefCell::new(Vec::new())};}
struct Guard(PhantomData<Rc<()>>);
impl Drop for Guard {
    fn drop(&mut self) {
        SCOPES.with(|s| {
            s.borrow_mut().pop();
        });
    }
}
impl Work {
    pub fn new(duration: Option<Duration>, operations: u64) -> Result<Self> {
        if operations == 0 {
            return Err("zero computation budget".into());
        }
        let deadline = duration
            .map(|d| Instant::now().checked_add(d).ok_or("deadline overflow"))
            .transpose()?;
        Ok(Self {
            deadline,
            remaining: Arc::new(AtomicU64::new(operations)),
            cancelled: Arc::new(AtomicBool::new(false)),
        })
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
    pub fn remaining_time(&self) -> Option<Duration> {
        self.deadline
            .map(|t| t.saturating_duration_since(Instant::now()))
    }
    pub fn remaining(&self) -> u64 {
        self.remaining.load(Ordering::Acquire)
    }
    pub fn check(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(CANCELLED.into());
        }
        if self.deadline.is_some_and(|t| Instant::now() >= t) {
            return Err(DEADLINE.into());
        }
        self.remaining
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .map_err(|_| OPERATIONS.to_string())?;
        Ok(())
    }
    pub fn run<T>(&self, run: impl FnOnce() -> Result<T>) -> Result<T> {
        SCOPES.with(|s| s.borrow_mut().push(self.clone()));
        let _guard = Guard(PhantomData);
        run()
    }
}
pub fn checkpoint() -> Result<()> {
    SCOPES.with(|s| {
        for work in s.borrow().iter() {
            work.check()?;
        }
        Ok(())
    })
}
