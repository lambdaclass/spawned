//! Observed causes the plan check (L8) and the shutdown order check (S2)
//! cannot predict, read from the library's own lifecycle trace (feature
//! `lifecycle-trace`, on by default): the supervisors' admission-gate
//! closes (`TClose`), their recovery rounds (`CSelect`, `CAssign`, `CStop`)
//! and the
//! kills of the starts (`SKill` in the unified-start trace). Each event is
//! recorded in the step that performs it. Recording neither awaits nor
//! yields, so it does not change a schedule: a run makes the same decisions
//! with the feature on or off.
//!
//! The recorders are process-wide, so a run holds [`RunGuard`] (one run at a
//! time per process; libFuzzer runs one anyway, the corpus tests queue).
//! Events are moved into this module's store by [`drain`]: a query after a
//! drain sees every event recorded up to that point.

#[cfg(feature = "lifecycle-trace")]
mod imp {
    use spawned_concurrency::lifecycle_trace::{self as lt, Event};
    use std::collections::{BTreeSet, HashMap};
    use std::sync::{Mutex, MutexGuard};

    #[derive(Default)]
    struct Store {
        /// Actors with a recorded `SKill` (an untrappable kill received
        /// while their start was undecided).
        killed: BTreeSet<u64>,
        /// Supervisors whose admission gate closed (`TClose`).
        closed: BTreeSet<u64>,
        /// Each supervisor's recorded events, in order.
        events: HashMap<u64, Vec<Event>>,
        /// Trace ids registered by the run (supervisors, systems).
        ids: BTreeSet<u64>,
    }

    static RUN: Mutex<()> = Mutex::new(());
    static STORE: Mutex<Option<Store>> = Mutex::new(None);
    /// Trace ids up to this one were taken out of the library's buffers.
    static SWEPT: Mutex<u64> = Mutex::new(0);

    fn lock<T>(m: &'static Mutex<T>) -> MutexGuard<'static, T> {
        m.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn with<R>(f: impl FnOnce(&mut Store) -> R) -> R {
        f(lock(&STORE).get_or_insert_with(Store::default))
    }

    pub struct RunGuard(#[allow(dead_code)] MutexGuard<'static, ()>);

    /// Start a run: a fresh store, and every start recorded from now on.
    pub fn begin() -> RunGuard {
        let guard = RunGuard(lock(&RUN));
        *lock(&STORE) = Some(Store::default());
        lt::record_start(0);
        guard
    }

    impl Drop for RunGuard {
        /// End the run: stop recording and take every buffered event of the
        /// trace ids allocated so far (they are allocated in order, and runs
        /// do not overlap), so nothing accumulates across runs.
        fn drop(&mut self) {
            let _ = lt::take_start();
            let last = with(|s| s.ids.last().copied()).unwrap_or(0);
            let mut swept = lock(&SWEPT);
            for id in *swept + 1..=last {
                let _ = lt::take_tree(id);
                let _ = lt::take(id);
            }
            *swept = (*swept).max(last);
            *lock(&STORE) = None;
        }
    }

    /// A supervisor's or system's trace id, drained from now on.
    pub fn register(id: u64) {
        with(|s| s.ids.insert(id));
    }

    /// Move the events recorded so far into the store.
    pub fn drain() {
        // Re-arming at once loses nothing: the run is the only recorder and
        // nothing else runs between the two calls (the simulator is
        // cooperative).
        let start = lt::take_start();
        lt::record_start(0);
        with(|s| {
            for e in start {
                if e.action == "SKill" {
                    s.killed.insert(e.c);
                }
            }
            let ids: Vec<u64> = s.ids.iter().copied().collect();
            for id in ids {
                for e in lt::take_tree(id) {
                    match e.action {
                        "TClose" => {
                            s.closed.insert(e.node);
                        }
                        // A nested generation's supervisor: its id is
                        // registered by its configure, this keeps it found.
                        "TAttach" => {
                            s.ids.insert(e.peer);
                        }
                        _ => {}
                    }
                }
                let events = lt::take(id);
                if !events.is_empty() {
                    s.events.entry(id).or_default().extend(events);
                }
            }
        });
    }

    /// How many events supervisor `id` has recorded (a mark for
    /// [`collateral`]).
    pub fn mark(id: u64) -> usize {
        with(|s| s.events.get(&id).map_or(0, Vec::len))
    }

    /// Supervisor `id`'s admission gate closed.
    pub fn gate_closed(id: u64) -> bool {
        with(|s| s.closed.contains(&id))
    }

    /// A recovery round of supervisor `id` that began at another slot (its
    /// `CSelect` origin) took over slot `child` (1-based declaration index)
    /// after event `since`: the supervisor stops that generation as
    /// collateral, not because it exited. `CAssign` (accepted) closes the
    /// generation's admission, `CStop` stops it; with `stopped`, only the
    /// latter counts.
    pub fn collateral(id: u64, child: usize, since: usize, stopped: bool) -> bool {
        with(|s| {
            let Some(events) = s.events.get(&id) else {
                return false;
            };
            let origin = |round: u64| {
                events
                    .iter()
                    .find(|e| e.action == "CSelect" && e.round == round)
                    .map(|e| e.child)
            };
            events.iter().skip(since).any(|e| {
                e.child == child
                    && (e.action == "CStop"
                        || (!stopped && e.action == "CAssign" && e.arg == "true"))
                    && origin(e.round).is_some_and(|o| o != child)
            })
        })
    }

    /// Actor `id` received an untrappable kill (`SKill`; the trace numbers
    /// a start by its `ActorId`, which displays as that number).
    pub fn killed(id: spawned_concurrency::ActorId) -> bool {
        let id: u64 = id.to_string().parse().unwrap_or(0);
        with(|s| s.killed.contains(&id))
    }

    /// Supervisor `id`'s events so far (the TLA+ trace export).
    pub fn events(id: u64) -> Vec<Event> {
        drain();
        with(|s| s.events.get(&id).cloned().unwrap_or_default())
    }
}

/// Without the feature nothing is observed: no exemption applies.
#[cfg(not(feature = "lifecycle-trace"))]
mod imp {
    pub struct RunGuard;
    pub fn begin() -> RunGuard {
        RunGuard
    }
    pub fn drain() {}
    pub fn mark(_: u64) -> usize {
        0
    }
    pub fn gate_closed(_: u64) -> bool {
        false
    }
    pub fn collateral(_: u64, _: usize, _: usize, _: bool) -> bool {
        false
    }
    pub fn killed(_: spawned_concurrency::ActorId) -> bool {
        false
    }
}

pub use imp::*;
