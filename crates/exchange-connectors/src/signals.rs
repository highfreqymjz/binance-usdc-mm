//! SIGTERM and SIGINT enter the same controlled stop as the stop file
//! (`daemon`): the handler only sets a flag, which is async-signal-safe;
//! the service loop reads it on its next turn, latches `shutdown_requested`,
//! cancels what the kernel's exit plan allows and writes `Stopped`. Startup
//! steps before the loop read it too (`daemon::run_stoppable`), and so does
//! the watchdog while it waits for the primary's lease. A
//! second signal changes nothing; SIGKILL still ends the process at once
//! (the venue deadman covers resting orders then). Standard library and the
//! existing `libc` dependency only.
use crate::Result;
use std::sync::atomic::{AtomicBool, Ordering};

static REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    REQUESTED.store(true, Ordering::SeqCst);
}

/// Installs the handler for SIGTERM and SIGINT, process-wide. Restarting
/// interrupted system calls keeps blocking reads in workers unaffected.
pub(crate) fn install() -> Result<()> {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // A zeroed sigaction is a valid empty one (no flags, empty mask);
        // the handler is set below.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        // `action.sa_mask` is a valid sigset_t owned by `action`.
        if unsafe { libc::sigemptyset(&mut action.sa_mask) } != 0 {
            return Err("cannot initialize the signal mask".into());
        }
        // `action` is fully initialized; the old action is not needed.
        if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
            return Err(format!("cannot install the handler for signal {signal}"));
        }
    }
    Ok(())
}

/// The flag the installed handler sets.
pub(crate) fn requested() -> &'static AtomicBool {
    &REQUESTED
}

#[cfg(test)]
mod tests {
    /// A real SIGTERM, raised in this test process after the handler is
    /// installed, sets the flag the service loop reads instead of ending
    /// the process. Other tests never read this flag (`daemon` takes it
    /// only on the production entry).
    #[test]
    fn sigterm_and_sigint_set_the_stop_flag_instead_of_killing_the_process() {
        use std::sync::atomic::Ordering;
        super::install().unwrap();
        for signal in [libc::SIGTERM, libc::SIGINT] {
            super::requested().store(false, Ordering::SeqCst);
            // Delivered to this thread before raise returns.
            assert_eq!(unsafe { libc::raise(signal) }, 0);
            assert!(super::requested().load(Ordering::SeqCst), "signal {signal}");
        }
        super::requested().store(false, Ordering::SeqCst);
    }
}
