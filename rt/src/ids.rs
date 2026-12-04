//! Id counter seam for library code (D5).
//!
//! In normal builds [`next`] is `counter.fetch_add(1, Relaxed)`, the same
//! code as calling it directly. Under `--cfg spawned_sim` a world that runs
//! alone in the process draws from its own counters, so actor, monitor and
//! trace ids depend only on the run (see `tasks::sim::next_id`).
#![doc(hidden)] // id plumbing for spawned-concurrency; no stability promise

use std::sync::atomic::AtomicU64;

/// The next id from the process-wide `counter` (per world under the
/// simulator).
#[inline]
pub fn next(counter: &'static AtomicU64) -> u64 {
    #[cfg(all(spawned_sim, feature = "async"))]
    {
        crate::tasks::sim::next_id(counter)
    }
    #[cfg(not(all(spawned_sim, feature = "async")))]
    {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }
}
