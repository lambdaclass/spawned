//! Observed causes the plan check (L8) and the shutdown order check (S2)
//! cannot predict, read from the library's own lifecycle trace (feature
//! `lifecycle-trace`, on by default): the supervisors' admission-gate
//! closes (`TClose`), their recovery rounds (`CSelect`, `CStop`) and the
//! kills of the starts (`SKill` in the unified-start trace). Each event is
//! recorded in the step that performs it. Recording neither awaits nor
//! yields, so it does not change a schedule: a run makes the same decisions
//! with the feature on or off.
//!
//! The recorders are process-wide, so a run holds [`RunGuard`] (one run at a
//! time per process; libFuzzer runs one anyway, the corpus tests queue).
//! The simulator drops a run's remaining tasks after its body, so after the
//! guard, and they may record more events for the run's ids: the thread's
//! next run, or its exit, takes them (a thread's runs are sequential).
//! Events are moved into this module's store by [`drain`]: a query after a
//! drain sees every event recorded up to that point.

#[cfg(feature = "lifecycle-trace")]
mod imp {
    use spawned_concurrency::lifecycle_trace::{self as lt, Event};
    use std::collections::{BTreeSet, HashMap};
    use std::sync::{Mutex, MutexGuard};

    #[derive(Default)]
    struct Store {
        /// Per start (its `ActorId` number): an `SKill` was recorded before
        /// its `SResolve`, and the row that `SResolve` recorded. The
        /// unified-start trace is one stream, in the order of its steps.
        killed: BTreeSet<u64>,
        resolved: HashMap<u64, (&'static str, bool)>,
        /// Supervisors whose admission gate closed (`TClose`).
        closed: BTreeSet<u64>,
        /// Each supervisor's recorded events, in order.
        events: HashMap<u64, Vec<Event>>,
        /// Trace ids registered by the run (supervisors, systems).
        ids: BTreeSet<u64>,
    }

    static RUN: Mutex<()> = Mutex::new(());
    static STORE: Mutex<Option<Store>> = Mutex::new(None);
    /// The highest process-global trace id swept so far.
    static SWEPT: Mutex<u64> = Mutex::new(0);

    /// The ids a run's buffers can hold, given the highest id it registered.
    /// Under the simulator (D5) a world alone in the process numbers its
    /// trace ids from 1, so its run sweeps `1..=last`; a world created
    /// beside another draws from the process-global counter above
    /// `SHARED_IDS`, swept from the last one swept, never across the gap.
    fn run_range(last: u64, swept: u64) -> (u64, u64) {
        let shared = spawned_rt::tasks::sim::SHARED_IDS;
        if last < shared {
            (1, last)
        } else {
            (swept.max(shared - 1) + 1, last)
        }
    }

    /// The ids of this thread's last run, swept again once its teardown is
    /// over: at the thread's next run or at its exit.
    struct Pending(std::cell::Cell<(u64, u64)>);
    impl Drop for Pending {
        fn drop(&mut self) {
            let (lo, hi) = self.0.get();
            sweep(lo, hi);
        }
    }
    thread_local! {
        static PENDING: Pending = const { Pending(std::cell::Cell::new((1, 0))) };
    }

    /// Take every buffered event of trace ids `lo..=hi`.
    fn sweep(lo: u64, hi: u64) {
        for id in lo..=hi {
            let _ = lt::take_tree(id);
            let _ = lt::take(id);
        }
    }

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
        // This thread's last run is over, its teardown included.
        let (lo, hi) = PENDING.with(|p| p.0.get());
        sweep(lo, hi);
        *lock(&STORE) = Some(Store::default());
        lt::record_start(0);
        guard
    }

    impl Drop for RunGuard {
        /// End the run: stop recording and take every buffered event of the
        /// trace ids it allocated (they are allocated in order, and runs do
        /// not overlap; see [`run_range`]), so nothing accumulates across
        /// runs.
        fn drop(&mut self) {
            let _ = lt::take_start();
            let last = with(|s| s.ids.last().copied()).unwrap_or(0);
            let mut swept = lock(&SWEPT);
            let (lo, hi) = run_range(last, *swept);
            sweep(lo, hi);
            if hi >= lo {
                if hi >= spawned_rt::tasks::sim::SHARED_IDS {
                    *swept = hi;
                }
                let _ = PENDING.try_with(|p| p.0.set((lo, hi)));
            }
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
                match e.action {
                    "SKill" => {
                        s.killed.insert(e.c);
                    }
                    "SResolve" => {
                        let killed = s.killed.contains(&e.c);
                        s.resolved.entry(e.c).or_insert((e.y, killed));
                    }
                    _ => {}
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
    /// `CSelect` origin) stopped slot `child`'s generation (1-based
    /// declaration index) after event `since` (`CStop`): the supervisor
    /// stopped it as collateral, not because it exited. A round records
    /// `CStop` only while the supervisor's gate is open
    /// (`run_recoveries`), and a supervisor's shutdown closes the gate
    /// before it stops any child, so no `CStop` follows the shutdown's stop
    /// of that generation.
    pub fn collateral(id: u64, child: usize, since: usize) -> bool {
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
                    && e.action == "CStop"
                    && origin(e.round).is_some_and(|o| o != child)
            })
        })
    }

    /// Start `id`'s readiness decision recorded row 2 (`kill`), and its
    /// kill (`SKill`) was recorded before that decision (`SResolve`): the
    /// init timer did not win (row 1), and the kill came first. The trace
    /// numbers a start by its `ActorId`, which displays as that number.
    pub fn killed_before_decision(id: spawned_concurrency::ActorId) -> bool {
        let id: u64 = id.to_string().parse().unwrap_or(0);
        with(|s| s.resolved.get(&id) == Some(&("kill", true)))
    }

    /// Start `id`'s kill (`SKill`) was recorded before its readiness
    /// decision (`SResolve`): only the init timer (row 1) outranks it, so
    /// the decision is not row 9.
    pub fn killed_first(id: spawned_concurrency::ActorId) -> bool {
        let id: u64 = id.to_string().parse().unwrap_or(0);
        with(|s| s.resolved.get(&id).is_some_and(|r| r.1))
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
    pub fn collateral(_: u64, _: usize, _: usize) -> bool {
        false
    }
    pub fn killed_before_decision(_: spawned_concurrency::ActorId) -> bool {
        false
    }
    pub fn killed_first(_: spawned_concurrency::ActorId) -> bool {
        false
    }
}

pub use imp::*;
