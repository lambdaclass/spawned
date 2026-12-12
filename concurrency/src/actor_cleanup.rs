//! Shared terminal publication for actor futures and native threads.
use crate::lifecycle_trace as trace;
use crate::{
    child_handle::ActorId,
    error::ExitReason,
    link::{LinkNotices, LinkTable, LinkedExitReason},
    monitor::{MonitorCleanup, MonitorTable},
};
use spawned_rt::sync::watch;

/// Subscriber code must not replace a lifecycle failure or interrupt recovery.
pub(crate) fn log_safely(log: impl FnOnce()) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(log)) {
        crate::mailbox::dispose_panic(payload);
    }
}

/// `stopped()` did not run for this exit (decision 2: a kill, an untrapped
/// exit signal or link notice, or the runtime dropping the actor). Logged at
/// `debug` for every skip, whether or not the actor overrides `stopped()`
/// (there is no cheap way to know): an application whose cleanup must run
/// traps exits (`ctx.trap_exit(true)`) so a parent's shutdown runs it.
pub(crate) fn log_stopped_skipped(
    actor: ActorId,
    actor_type: &'static str,
    cause: &'static str,
    reason: Option<&ExitReason>,
    has_stopped: bool,
) {
    let reason = reason.cloned().unwrap_or(ExitReason::Killed);
    if has_stopped && first_skip_of(actor_type) {
        log_safely(|| {
            tracing::warn!(event = "stopped_skipped", actor = %actor, actor_type, cause,
                reason = %reason, "stopped() skipped: the exit was not begun by the actor, \
                an administrative stop or its parent. As in OTP, a kill or an untrapped \
                exit signal (including a supervisor's or system's shutdown of an actor \
                that does not trap exits) skips it; call ctx.trap_exit(true) in started() \
                to run it on shutdown, or move cleanup that must always run into Drop. \
                Logged once per actor type; later skips are logged at debug");
        });
        return;
    }
    log_safely(|| {
        tracing::debug!(event = "stopped_skipped", actor = %actor, actor_type, cause,
            reason = %reason, "stopped() skipped: the exit was not begun by the actor, \
            an administrative stop or its parent");
    });
}

/// True the first time an actor type's overridden `stopped()` is skipped.
/// Only the skip path takes this lock, and only for actors that override
/// `stopped()`.
fn first_skip_of(actor_type: &'static str) -> bool {
    static WARNED: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    let mut warned = WARNED.lock().unwrap_or_else(|p| p.into_inner());
    if warned.contains(&actor_type) {
        return false;
    }
    warned.push(actor_type);
    true
}

/// Constructed before dispatch, so even a never-polled actor has cleanup.
/// [`die`](Self::die) is the death point D; dropping it is publication.
///
/// D is one boundary, whatever drives it (the run loop, or the runtime
/// dropping the actor): exit pending for dropped replies, job admission
/// closed and every job cancelled, outgoing replies and exit signals fenced,
/// the final reason fixed with the link table closed and admission sealed,
/// and every open deferred reply answered. The caller then answers its
/// queued requests (the mode's mailbox discharge) and only then destroys
/// payloads and state; publication comes last, when this is dropped.
pub(crate) struct ActorCleanup<C: Fn()> {
    id: ActorId,
    metrics: crate::instrumentation::ActorObservation,
    links: LinkTable,
    cause: LinkedExitReason,
    monitors: Option<MonitorCleanup>,
    completion: watch::Sender<Option<ExitReason>>,
    reason: Option<ExitReason>,
    notices: Option<LinkNotices>,
    cancel: C,
    failures: Option<std::sync::Arc<crate::mailbox::DropFailures>>,
    /// The reply registry, sealed with the final reason at D.
    replies: Option<std::sync::Arc<crate::reply::registry::Registry>>,
    /// The owner's jobs: admission closes and they are cancelled at D.
    jobs: Option<std::sync::Arc<crate::reply::jobs::JobSet>>,
    /// A runtime drop skipped `stopped()`: logged once every obligation is
    /// answered (a subscriber is user code).
    skip_log: Option<ExitReason>,
    /// [`discharged`](Self::discharged) ran.
    discharged: bool,
    /// A fenced kill the runtime drop's swap consumed: recorded before D,
    /// notified (the stop wake may run user wakers) once every obligation
    /// of the death point is answered.
    #[cfg(feature = "introspection")]
    kill_notice: Option<crate::link::KillNotice>,
    /// The startup cell and the start edge's parent (unified start): the
    /// edge's notice is disposed of through the cell at publication.
    startup: Option<(std::sync::Arc<crate::start::StartupCell>, Option<ActorId>)>,
    /// The start-time name, released at publication before any notice.
    name: Option<crate::registry::RegistrationGuard>,
    /// The instance, for its `spawned::crash` report.
    report: Option<std::sync::Arc<crate::link::SignalTarget>>,
    /// The final reason was not imposed by a signal, a kill or a runtime
    /// drop: if it is abnormal, it is reported once every obligation is
    /// answered (a subscriber is user code).
    own_reason: bool,
    /// The instance's entry in the process-wide actor table (`console`),
    /// removed at publication.
    #[cfg(any(feature = "console", feature = "introspection"))]
    listed: Option<crate::introspection::table::Listed>,
    /// S8: the instance's managed scope, whose owned members get the
    /// parent exit at publication, ahead of the link notices.
    #[cfg(feature = "async")]
    owner: Option<std::sync::Arc<crate::system::Scope>>,
}
impl<C: Fn()> ActorCleanup<C> {
    pub(crate) fn new(
        id: ActorId,
        links: LinkTable,
        cause: LinkedExitReason,
        monitors: MonitorTable,
        completion: watch::Sender<Option<ExitReason>>,
        cancel: C,
    ) -> Self {
        Self {
            id,
            metrics: crate::instrumentation::ActorObservation::new(),
            links,
            cause,
            monitors: Some(MonitorCleanup(monitors)),
            completion,
            reason: None,
            notices: None,
            cancel,
            failures: None,
            replies: None,
            jobs: None,
            skip_log: None,
            #[cfg(feature = "introspection")]
            kill_notice: None,
            discharged: false,
            startup: None,
            name: None,
            report: None,
            own_reason: false,
            #[cfg(any(feature = "console", feature = "introspection"))]
            listed: None,
            #[cfg(feature = "async")]
            owner: None,
        }
    }
    /// S8: stop `scope`'s owned members at this instance's publication.
    #[cfg(feature = "async")]
    pub(crate) fn with_owner(
        mut self,
        scope: Option<std::sync::Arc<crate::system::Scope>>,
    ) -> Self {
        self.owner = scope;
        self
    }
    /// The instance's startup cell and its start edge's parent.
    pub(crate) fn with_startup(
        mut self,
        cell: std::sync::Arc<crate::start::StartupCell>,
        edge_peer: Option<ActorId>,
    ) -> Self {
        self.startup = Some((cell, edge_peer));
        self
    }
    /// The start-time name, held until publication.
    pub(crate) fn with_name(mut self, name: Option<crate::registry::RegistrationGuard>) -> Self {
        self.name = name;
        self
    }
    /// Emit the `spawned::crash` report for this instance (introspection).
    pub(crate) fn with_report(mut self, signal: std::sync::Arc<crate::link::SignalTarget>) -> Self {
        self.report = Some(signal);
        self
    }
    /// List the instance in the process-wide actor table until publication
    /// (`console` feature; a no-op without it). Called once its start has
    /// committed: one shard write lock now and one at publication, nothing
    /// on send, dispatch or a turn.
    #[cfg_attr(
        not(any(feature = "console", feature = "introspection")),
        allow(unused_mut)
    )]
    pub(crate) fn with_listing(mut self, _handle: &crate::ChildHandle) -> Self {
        #[cfg(any(feature = "console", feature = "introspection"))]
        {
            self.listed = Some(crate::introspection::table::insert(_handle));
        }
        self
    }
    /// Seal `replies` with the final reason at D, inside the exit-table
    /// critical section: callers then get `ActorStopped(final reason)` and
    /// later sends `NoProc`.
    pub(crate) fn with_replies(
        mut self,
        replies: std::sync::Arc<crate::reply::registry::Registry>,
    ) -> Self {
        self.replies = Some(replies);
        self
    }
    pub(crate) fn with_jobs(mut self, jobs: std::sync::Arc<crate::reply::jobs::JobSet>) -> Self {
        self.jobs = Some(jobs);
        self
    }
    pub(crate) fn with_mailbox_failures(
        mut self,
        failures: std::sync::Arc<crate::mailbox::DropFailures>,
    ) -> Self {
        self.failures = Some(failures);
        self
    }
    /// The death point D: the requested reason becomes final and the link
    /// table closes, taking one notice per link (delivered at publication).
    /// Idempotent; returns the final reason.
    pub(crate) fn die(&mut self) -> ExitReason {
        self.reach_death(false)
    }

    /// D reached because the runtime dropped the actor before it got there
    /// (G1): `Killed` unless a non-`Normal` reason was already requested.
    pub(crate) fn die_dropped(&mut self) -> ExitReason {
        self.reach_death(true)
    }

    fn reach_death(&mut self, dropped: bool) -> ExitReason {
        if let Some(reason) = &self.reason {
            return reason.clone();
        }
        // Exit pending: dropped replies wait for D; jobs stop being admitted
        // and are cancelled (the job join comes after publication).
        if let Some(replies) = &self.replies {
            replies.exiting();
        }
        // From here until every caller is answered, the payloads framework
        // code drops for this owner (a scheduled emit expiring, a job's
        // refused outcome) are held, on whatever thread drops them.
        if let Some(failures) = &self.failures {
            failures.hold();
        }
        if let Some(jobs) = &self.jobs {
            jobs.cancel_all();
        }
        // Fence outgoing replies and exit signals before the final reason is
        // visible (outside any trace section: an in-flight signal may need
        // one). Later ones are refused; those in flight finish first, so a
        // signal sent before death precedes the death notices. A gate holder
        // is synchronous and never awaits this actor or runs a user callback;
        // otherwise runtime-drop cleanup could deadlock here.
        if let Some(replies) = &self.replies {
            replies.fence();
        }
        let id = self.id.raw();
        // Tier 1: the activity word is DEAD from here (no activity begins
        // and no fenced kill commits after it). A runtime drop's open
        // activity ends in this swap, which consumes its kill bit: a kill
        // committed on it is recorded before the reason is decided (I9);
        // its notification waits for the discharge (no user code before
        // every caller is answered). The drop's swap and D are two steps
        // (`Introspection.tla` `DropSwap`, `Die`): an ordinary kill may
        // come between them.
        trace::intro_section(id, || {
            #[cfg(feature = "introspection")]
            if let Some(signal) = &self.report {
                if crate::introspection::activity::kill_committed(signal.meta.activity().die()) {
                    self.kill_notice = crate::link::kill_record(signal);
                }
            }
            if dropped {
                trace::intro(id, "Drop", "");
            }
        });
        let mut skipped = false;
        let mut own_reason = false;
        let reason = trace::life_section(id, || {
            let mut request = crate::link::lock_request(&self.cause);
            let reason = if dropped {
                skipped = !request.hook_begun();
                request.runtime_drop()
            } else {
                request.die()
            };
            // OTP's proc_lib crash report: for a reason the actor produced
            // itself, not one a signal, kill or drop imposed.
            own_reason = !dropped && !request.is_signalled();
            drop(request);
            trace::life_emit(id, || {
                trace::LifeEvent::new(if dropped { "Drop" } else { "Die" }, id)
                    .x(trace::life_reason(&reason))
            });
            trace::intro(id, "Die", trace::intro_reason(&reason));
            self.close(reason)
        });
        if skipped {
            self.skip_log = Some(reason.clone());
        }
        // A start never decided (a runtime drop, an unwound lifecycle) fails
        // with the final reason.
        if let Some((cell, _)) = &self.startup {
            cell.fail_at_death(&reason);
        }
        self.own_reason = own_reason;
        fail_point!("actor.at_death");
        // Every open deferred reply (and every exit-pending one) is answered
        // with the final reason, before any destructor runs. Their wake-ups
        // wait until the mailbox's queued requests are answered too
        // ([`discharged`](Self::discharged)): no waker runs between two
        // answers.
        if let Some(replies) = &self.replies {
            replies.begin_discharge();
            replies.close();
        }
        reason
    }

    /// The instance's tier 1 slot, for the run loop's poll stamps.
    #[cfg_attr(not(feature = "async"), allow(dead_code))]
    pub(crate) fn activity_ref(&self) -> crate::introspection::ActivityRef<'_> {
        #[cfg(feature = "introspection")]
        {
            self.report.as_deref().map(|signal| signal.meta.activity())
        }
        #[cfg(not(feature = "introspection"))]
        {
            std::marker::PhantomData
        }
    }

    /// The owner's registry (none for an actor without replies).
    #[cfg_attr(not(feature = "async"), allow(dead_code))]
    pub(crate) fn replies(&self) -> Option<&crate::reply::registry::Registry> {
        self.replies.as_deref()
    }

    /// Answer a destroyed turn's own caller at the death point (its slot is
    /// held by the turn's `PendingReply`, not listed in the registry).
    #[cfg_attr(not(feature = "async"), allow(dead_code))]
    pub(crate) fn answer_turn(
        &self,
        caller: std::sync::Arc<dyn crate::reply::registry::Closeable>,
    ) {
        if let Some(replies) = &self.replies {
            replies.answer_turn(caller);
        }
    }

    /// Every obligation of the death point is answered (the mode answered
    /// its queued requests after [`die`](Self::die)): now run the deferred
    /// wake-ups, then log a skipped `stopped()`, then destroy what the jobs'
    /// cancellation released. Call it before destroying the mailbox's
    /// payloads and the state. Idempotent.
    pub(crate) fn discharged(&mut self) {
        if std::mem::replace(&mut self.discharged, true) {
            return;
        }
        if let Some(replies) = &self.replies {
            replies.end_discharge();
        }
        #[cfg(feature = "introspection")]
        if let Some(notice) = self.kill_notice.take() {
            notice.notify();
        }
        if let Some(reason) = self.skip_log.take() {
            log_stopped_skipped(self.id, "", "runtime_drop", Some(&reason), false);
        }
        if self.own_reason {
            self.crash_report();
        }
        // Payloads the exit's job cancellation released: destroyed only now.
        if let Some(jobs) = &self.jobs {
            jobs.dispose_cancelled();
        }
        if let Some(failures) = &self.failures {
            failures.release();
        }
    }
    /// The `spawned::crash` report, if the final reason is abnormal. Out of
    /// line and cold: the death path's code stays as small as it was.
    #[cold]
    #[inline(never)]
    fn crash_report(&mut self) {
        self.own_reason = false;
        let (Some(signal), Some(reason)) = (&self.report, &self.reason) else {
            return;
        };
        if !reason.is_abnormal() {
            return;
        }
        let links = self
            .notices
            .as_ref()
            .map(crate::link::LinkNotices::peers)
            .unwrap_or_default();
        crate::introspection::crash_report(signal, reason, &links);
    }
    fn close(&mut self, reason: ExitReason) -> ExitReason {
        let replies = self.replies.as_deref();
        self.notices = Some(crate::link::close_links_at_death(
            self.id,
            &self.links,
            &reason,
            |reason| {
                if let Some(replies) = replies {
                    replies.seal(reason);
                }
            },
        ));
        self.reason = Some(reason.clone());
        reason
    }
    /// Record a cleanup failure after D (state or queued-envelope
    /// destructor): it never changes the final reason.
    pub(crate) fn cleanup_failed(&self, message: String) {
        if let Some(failures) = &self.failures {
            failures.record(message);
        }
    }
}
impl<C: Fn()> Drop for ActorCleanup<C> {
    fn drop(&mut self) {
        // Normally D was reached already; otherwise the runtime dropped the
        // actor (G1) and nothing of it is left to destroy.
        let reason = self.die_dropped();
        self.discharged();
        if let Some(message) = self.failures.as_ref().and_then(|f| f.first()) {
            // Subscriber code must not unwind through a receiver/actor teardown.
            log_safely(|| {
                tracing::warn!(event = "actor_cleanup_failed", actor = %self.id, %message, %reason,
                    "destructor failed after the death point");
            });
        }
        (self.cancel)();
        drop(self.monitors.take());
        self.metrics.finish(&reason);
        // Publication: the link notices taken at D are delivered, then
        // wait_exit, join and monitors observe the final reason. Delivering
        // first keeps v0.7's guarantee that once `wait_exit` returns, every
        // linked peer's `Exit` is already queued (or its exit requested).
        // The trace's `Publish` is this point: destruction is over and the
        // notices are delivered after it.
        let id = self.id.raw();
        // The start-time name is released first, after destruction and
        // before any notice, wait_exit or answer (unified start 5.2, 7).
        drop(self.name.take());
        trace::life_section(id, || {
            trace::life_emit(id, || trace::LifeEvent::new("Publish", id));
            trace::intro(id, "Publish", "");
        });
        let mut notices = self.notices.take();
        trace::start_section(|| {
            #[cfg(feature = "lifecycle-trace")]
            if crate::link::lock_request(&self.cause).trace == trace::StartRole::Parent {
                trace::start_emit_env(|| trace::StartEvent::new("PPublish", 0));
            }
            // S8: the scope's polite Shutdown to its owned members, part of
            // the parent's `PPublish` step and ahead of the link notices (a
            // trapping member dispatches it before a `Normal` notice).
            #[cfg(feature = "async")]
            let expecting = self
                .owner
                .as_ref()
                .map(|owner| owner.stop_members(self.id, &reason));
            // Between the polite stop and the link notices' delivery.
            #[cfg(feature = "async")]
            if expecting.as_ref().is_some_and(|e| !e.is_empty()) {
                fail_point!("scope.before_owner_notices");
            }
            // The start edge's notice is disposed of by the commitment and
            // the waiter; the others are ordinary.
            let edge = match &self.startup {
                Some((cell, peer)) => {
                    let notice =
                        peer.and_then(|peer| notices.as_mut().and_then(|n| n.take_notice(peer)));
                    cell.publish(&reason, notice)
                }
                None => None,
            };
            let fenced = notices
                .take()
                .map(|notices| notices.deliver_reporting_fenced())
                .unwrap_or_default();
            if let Some(edge) = edge {
                edge.deliver();
            }
            #[cfg(feature = "async")]
            if let (Some(owner), Some(expecting)) = (&self.owner, expecting) {
                owner.stop_unnotified(expecting, &fenced);
            }
            #[cfg(not(feature = "async"))]
            drop(fenced);
        });
        // Unlisted just before publication: once `wait_exit()` is ready,
        // `introspection::info(id)` is `None` (OTP: `undefined`).
        #[cfg(any(feature = "console", feature = "introspection"))]
        drop(self.listed.take());
        self.completion.send_replace(Some(reason.clone()));
        // Answers become available only now that wait_exit is published.
        if let Some((cell, _)) = &self.startup {
            cell.published(&reason);
        }
    }
}

/// Destroy state after D. A destructor panic never changes the final reason;
/// it is returned as a cleanup failure.
pub(crate) fn finish_actor_state<A>(actor: A) -> Option<String> {
    let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(actor)))
    else {
        return None;
    };
    let message = crate::error::panic_message(&*payload);
    crate::mailbox::dispose_panic(payload);
    log_safely(|| {
        tracing::warn!(event = "actor_state_cleanup_failed", actor_type = std::any::type_name::<A>(),
            secondary = %message, "actor state destructor panicked after the death point");
    });
    Some(format!("actor state destructor: {message}"))
}

/// Captured as one value by the dispatch closure, so a never-polled actor
/// dropped with its runtime still reaches D, then answers its queued
/// requests (`discharge`), then destroys its payload, then publishes,
/// without relying on the compiler's order for disjoint closure captures.
pub(crate) struct ActorStartup<P, C: Fn()> {
    payload: Option<P>,
    cleanup: Option<ActorCleanup<C>>,
    /// Answers the queued requests and returns what it drained, each item
    /// destroyed on its own (contained) once the wake-ups ran.
    discharge: fn(&mut P) -> Vec<Box<dyn Send>>,
}
impl<P, C: Fn()> ActorStartup<P, C> {
    pub(crate) fn new(
        payload: P,
        cleanup: ActorCleanup<C>,
        discharge: fn(&mut P) -> Vec<Box<dyn Send>>,
    ) -> Self {
        Self {
            payload: Some(payload),
            cleanup: Some(cleanup),
            discharge,
        }
    }
    pub(crate) fn into_parts(mut self) -> (P, ActorCleanup<C>) {
        (self.payload.take().unwrap(), self.cleanup.take().unwrap())
    }
}
impl<P, C: Fn()> Drop for ActorStartup<P, C> {
    fn drop(&mut self) {
        if let Some(cleanup) = &mut self.cleanup {
            cleanup.die_dropped();
        }
        if let Some(mut payload) = self.payload.take() {
            // Answers the queued requests; their payloads are destroyed with
            // the rest of the startup payload, after the wake-ups.
            let queued = (self.discharge)(&mut payload);
            if let Some(cleanup) = &mut self.cleanup {
                cleanup.discharged();
            }
            // One at a time: a panicking destructor must not unwind into the
            // next one (that would abort).
            for item in queued {
                if let Err(panic) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(item)))
                {
                    let message = crate::error::panic_message(&*panic);
                    crate::mailbox::dispose_panic(panic);
                    if let Some(cleanup) = &mut self.cleanup {
                        cleanup.cleanup_failed(message);
                    }
                }
            }
            if let Err(panic) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload)))
            {
                let message = crate::error::panic_message(&*panic);
                crate::mailbox::dispose_panic(panic);
                if let Some(cleanup) = &mut self.cleanup {
                    cleanup.cleanup_failed(format!("actor startup payload destructor: {message}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod state_drop_tests {
    use super::*;
    struct Explodes;
    impl Drop for Explodes {
        fn drop(&mut self) {
            panic!("secondary state failure");
        }
    }
    #[test]
    fn destructor_failure_is_a_cleanup_failure_not_a_reason() {
        assert_eq!(
            finish_actor_state(Explodes),
            Some("actor state destructor: secondary state failure".into())
        );
        assert_eq!(finish_actor_state(()), None);
    }
}
