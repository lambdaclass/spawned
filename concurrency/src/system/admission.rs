//! Admission in the global lock order (unified start 3, 4.1 and 5.1): the
//! owner's admission gate (rank 1), then one group's admission state (rank
//! 2, never two at once), then a scope's own state. A start's commit, a
//! supervised generation's commit and the readiness commit decide under
//! these locks, and closure takes the same lock it closes, so every
//! admission is ordered with every closure.
//!
//! Shared with the Loom model (`tests/start_commit_loom.rs`), which supplies
//! the synchronization types through `super`. The callbacks run under the
//! locks: the commit's own (inner-rank) locks and the trace's commit point,
//! never user code.

use super::sync::{Mutex, MutexGuard};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A state whose lock decides admission: a gate, a group or a scope.
pub(crate) trait Admits {
    /// Admission is open.
    fn admits(&self) -> bool;
    /// Close admission (once closed it stays closed).
    fn close(&mut self);
}

impl Admits for bool {
    fn admits(&self) -> bool {
        *self
    }
    fn close(&mut self) {
        *self = false;
    }
}

/// Close `state`'s admission under its own lock; `also` runs under it.
pub(crate) fn close<T: Admits>(state: &Mutex<T>, also: impl FnOnce(&mut T)) {
    let mut state = lock(state);
    state.close();
    also(&mut state);
}

/// A scope's (or system's) admission gate, rank 1 of the global lock order.
pub(crate) struct Admission(pub(super) Mutex<bool>);
impl Admission {
    pub(crate) fn new() -> super::sync::Arc<Self> {
        super::sync::Arc::new(Self(Mutex::new(true)))
    }
    pub(crate) fn close(&self) {
        close(&self.0, |_| {});
    }
    pub(crate) fn is_open(&self) -> bool {
        *lock(&self.0)
    }
    /// Commit a terminal decision and close admission under the same lock.
    /// The callback must not reenter admission or perform shutdown cleanup.
    pub(crate) fn close_if_open(&self, f: impl FnOnce()) -> bool {
        let mut open = lock(&self.0);
        if !*open {
            return false;
        }
        f();
        *open = false;
        true
    }
    /// Atomically preserve a historical commitment or close the gate. Callbacks
    /// cannot reenter admission; `before_close` runs only for an open gate.
    pub(crate) fn close_unless(
        &self,
        preserve: impl FnOnce() -> bool,
        before_close: impl FnOnce(),
    ) -> bool {
        let mut open = lock(&self.0);
        if preserve() {
            return false;
        }
        if *open {
            before_close();
            *open = false;
        }
        true
    }
    pub(crate) fn if_open<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        let open = lock(&self.0);
        (*open).then(f)
    }
}

/// A group, as the admission cores reach it: looked up lazily (a `Weak`
/// upgraded only once the owner's gate is held, as before the cores were
/// shared), then its admission state locked (rank 2).
pub(crate) trait GroupRef {
    type State: Admits;
    fn state(&self) -> &Mutex<Self::State>;
}

/// What a start's commit finds at ranks 1 and 2.
pub(crate) enum Reserve<'a, A: GroupRef> {
    /// The owner's gate or the group is closed.
    Closed,
    /// The group is gone (its system was dropped).
    Gone,
    /// Both admit: the group and its state, still locked.
    Open(&'a A, &'a mut A::State),
}

/// A start's commit into a group (`ExecutionGroup::reserve_with`): the
/// owner's gate, then the group (looked up under the gate) and its lock;
/// `f` runs under both (the rest of the commit takes the inner ranks), also
/// to refuse. The guards are released before the group reference is
/// dropped. `f` should own nothing it does not use: whatever it captures by
/// value is dropped under the locks.
pub(crate) fn reserve<A: GroupRef, R>(
    gate: Option<&Admission>,
    group: impl FnOnce() -> Option<A>,
    f: impl FnOnce(Reserve<'_, A>) -> R,
) -> R {
    let gate_open = gate.map(|g| lock(&g.0));
    if gate_open.as_deref() == Some(&false) {
        return f(Reserve::Closed);
    }
    let Some(group) = group() else {
        return f(Reserve::Gone);
    };
    let result = {
        let mut state = lock(group.state());
        if state.admits() {
            f(Reserve::Open(&group, &mut state))
        } else {
            f(Reserve::Closed)
        }
    };
    drop(gate_open);
    drop(group);
    result
}

/// A reserved (supervised) generation's commit (`Scope::admit_commit`):
/// `commit` runs under the owner's gate, the group's lock (the group looked
/// up under the gate) and the scope's state, and only while all three admit
/// and `cancelled` is false; otherwise `refuse` runs (under the locks taken
/// so far). An unused `commit` is dropped after the locks are released.
pub(crate) fn admit_commit<A: GroupRef, S: Admits, R>(
    gate: Option<&Admission>,
    group: impl FnOnce() -> Option<A>,
    scope: &Mutex<S>,
    cancelled: impl FnOnce() -> bool,
    refuse: impl FnOnce() -> R,
    commit: impl FnOnce() -> R,
) -> R {
    let gate_open = gate.map(|g| lock(&g.0));
    if gate_open.as_deref() == Some(&false) {
        return refuse();
    }
    let Some(group) = group() else {
        return refuse();
    };
    let group_state = lock(group.state());
    let scope = lock(scope);
    if !group_state.admits() || !scope.admits() || cancelled() {
        return refuse();
    }
    commit()
}

/// The readiness commit (design 5.1, `Scope::ready_commit`): under the
/// owner's gate, the group's lock (the group looked up under the gate) and
/// the scope's state, `decide` gets whether all three admit and returns its
/// result and whether the instance became ready; `ready` then marks the
/// scope, still under the locks.
pub(crate) fn ready_commit<A: GroupRef, S: Admits, R>(
    gate: Option<&Admission>,
    group: impl FnOnce() -> Option<A>,
    scope: &Mutex<S>,
    decide: impl FnOnce(bool) -> (R, bool),
    ready: impl FnOnce(&mut S),
) -> R {
    let gate_open = gate.map(|g| lock(&g.0));
    let group = group();
    let group_state = group.as_ref().map(|g| lock(g.state()));
    let mut scope = lock(scope);
    let open = gate_open.as_deref() != Some(&false)
        && group_state.as_ref().is_some_and(|g| g.admits())
        && scope.admits();
    let (result, became_ready) = decide(open);
    if became_ready {
        ready(&mut scope);
    }
    result
}
