//! The startup commitment (unified start 5.1 and 6): one state word,
//! written once and only under the cell lock, that exactly one of the
//! child's decision and the init timer moves out of `Pending`; the timer's
//! cancellation; and the expiry instant the instance checks itself.
//!
//! Shared with the Loom model (`tests/start_commit_loom.rs`), which supplies
//! `Expiry` and the synchronization types through `super`. Nothing here runs
//! user code: the callbacks the cell passes record its own fields under the
//! cell lock, and a timer's cancel action only cancels or removes the timer.

use super::sync::{Arc, AtomicU8, Mutex, MutexGuard, Ordering};
use super::Expiry;

/// The immutable startup commitment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Commit {
    Pending = 0,
    Ready = 1,
    Failed = 2,
    Ignored = 3,
    TimedOut = 4,
}

impl Commit {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Ready,
            2 => Self::Failed,
            3 => Self::Ignored,
            4 => Self::TimedOut,
            _ => Self::Pending,
        }
    }
}

type OnCancel = Box<dyn FnOnce() + Send>;

/// Cancels a pending init timer at the commitment.
pub(crate) struct TimerCancel {
    /// `None` once cancelled; else what cancelling does (if armed yet).
    state: Mutex<Option<Option<OnCancel>>>,
}

impl Default for TimerCancel {
    fn default() -> Self {
        Self {
            state: Mutex::new(Some(None)),
        }
    }
}

impl TimerCancel {
    pub(crate) fn cancel(&self) {
        let action = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .flatten();
        if let Some(action) = action {
            action();
        }
    }
    /// What cancelling does; run at once if already cancelled.
    pub(crate) fn on_cancel(&self, action: OnCancel) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match state.as_mut() {
            Some(slot) => *slot = Some(action),
            None => {
                drop(state);
                action();
            }
        }
    }
}

/// What the cell lock guards: the init timer, its expiry and the rest of
/// the cell (`T`, reached through `Deref`).
pub(crate) struct Locked<T> {
    /// The init timer is armed and has not fired.
    pub(crate) timer: Option<Arc<TimerCancel>>,
    /// The init timer's absolute expiry: a decision at or after it is the
    /// timer's, whether or not its task has run (a blocked runtime may
    /// delay it).
    pub(crate) expires: Option<Expiry>,
    pub(crate) rest: T,
}

impl<T> std::ops::Deref for Locked<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.rest
    }
}

impl<T> std::ops::DerefMut for Locked<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.rest
    }
}

/// The commitment word and the cell lock.
pub(crate) struct Commitment<T> {
    state: AtomicU8,
    inner: Mutex<Locked<T>>,
}

impl<T> Commitment<T> {
    pub(crate) fn new(rest: T) -> Self {
        Self {
            state: AtomicU8::new(Commit::Pending as u8),
            inner: Mutex::new(Locked {
                timer: None,
                expires: None,
                rest,
            }),
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Locked<T>> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn commit(&self) -> Commit {
        Commit::from_u8(self.state.load(Ordering::Acquire))
    }

    /// The child's startup decision (design 5.1 and 6), under the child's
    /// exit request (rank 4), then the cell lock (rank 6). When the expiry
    /// has passed the timer's step is taken first (`expire`, the cell's
    /// [`Commitment::expire_if_due`]), as if it had fired; the expiry is
    /// checked again under the lock that commits, so a decision that stalls
    /// past it between the two cannot commit. `decide` gets the request and
    /// whether the timer already committed `TimedOut` (row 1), and returns
    /// the commitment it asks for and its result; `record` records that
    /// result if the commitment won (before the timer is cancelled);
    /// `decided` runs under the cell lock whatever won; `after` runs once
    /// the cell lock is released, still under the request.
    pub(crate) fn decide<Q, X>(
        &self,
        request: &Mutex<Q>,
        mut expire: impl FnMut(),
        decide: impl FnOnce(&mut Q, bool) -> (Commit, X),
        record: impl FnOnce(&mut T, &mut X),
        decided: impl FnOnce(&mut T, &X),
        after: impl FnOnce(),
    ) -> X {
        let mut request = request.lock().unwrap_or_else(|p| p.into_inner());
        let mut inner = loop {
            expire();
            let inner = self.lock();
            if self.commit() == Commit::Pending && inner.expires.is_some_and(Expiry::passed) {
                continue;
            }
            break inner;
        };
        let timed_out = self.commit() == Commit::TimedOut;
        let (to, mut result) = decide(&mut request, timed_out);
        self.try_commit(&mut inner, to, |rest| record(rest, &mut result));
        decided(&mut inner.rest, &result);
        drop(inner);
        after();
        drop(request);
        result
    }

    /// Commit `to` under the cell lock if nothing is committed: store it,
    /// `record` its metadata (the commitment instant anchors the cleanup
    /// deadline), then cancel the timer. Returns whether this commitment won.
    pub(crate) fn try_commit(
        &self,
        inner: &mut Locked<T>,
        to: Commit,
        record: impl FnOnce(&mut T),
    ) -> bool {
        if self.commit() != Commit::Pending {
            return false;
        }
        self.state.store(to as u8, Ordering::Release);
        record(&mut inner.rest);
        if let Some(timer) = inner.timer.take() {
            timer.cancel();
        }
        true
    }

    /// The timer's commitment if its expiry has passed and nothing is
    /// committed (taken by the instance itself). `timed_out` is
    /// [`Commitment::time_out`]'s. Returns whether it committed.
    pub(crate) fn expire_if_due(&self, timed_out: impl FnOnce(&mut T, bool)) -> bool {
        let mut inner = self.lock();
        if self.commit() != Commit::Pending || !inner.expires.is_some_and(Expiry::passed) {
            return false;
        }
        if let Some(timer) = inner.timer.take() {
            timer.cancel();
        }
        drop(inner);
        self.time_out(timed_out)
    }

    /// Arm the init timer, expiring at `expires`; `None` once committed.
    pub(crate) fn arm_timer(&self, expires: Expiry) -> Option<Arc<TimerCancel>> {
        let mut inner = self.lock();
        if self.commit() != Commit::Pending {
            return None;
        }
        let timer = Arc::new(TimerCancel::default());
        inner.timer = Some(timer.clone());
        inner.expires = Some(expires);
        Some(timer)
    }

    /// The init timer fired: commit `TimedOut` if nothing is committed.
    /// `timed_out` runs under the cell lock with whether it won. Returns
    /// whether it won.
    pub(crate) fn time_out(&self, timed_out: impl FnOnce(&mut T, bool)) -> bool {
        let mut inner = self.lock();
        inner.timer = None;
        let won = self.commit() == Commit::Pending;
        if won {
            self.state.store(Commit::TimedOut as u8, Ordering::Release);
        }
        timed_out(&mut inner.rest, won);
        won
    }
}
