//! Every end of an activity consumes the fenced kill's bit (design, "The
//! fenced kill", step 4; I9). These tests commit the kill with the slot's
//! CAS alone, **without** the watchdog's record, so the only thing that can
//! make the reason `Killed` is the end swap (or the death swap) returning
//! the bit. A path that drops the bit fails here: a turn's return or panic,
//! a status turn's end, `started()` and `stopped()` returning or panicking,
//! a threads-mode continuation, the runtime drop.

use crate::child_handle::ChildHandle;
use crate::error::ExitReason;
use crate::message::Message;
use crate::reply::PendingReply;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(10);

/// Commit a fenced kill on the actor's open activity, CAS only.
fn commit_only(handle: &ChildHandle) {
    let slot = handle.signal_target().meta.activity();
    let read = slot.read().expect("uncontended read");
    assert!(read.is_open(), "the activity is open");
    slot.commit_kill(&read).expect("the commit succeeds");
    assert!(slot.read().unwrap().kill_pending());
    // Nothing was recorded: the exit request has no reason yet.
    assert_eq!(handle.exit_reason(), None);
}

/// The final reason, waited for at most `LIMIT` (a lost bit leaves the
/// actor running: the test fails instead of hanging).
fn exit_within(handle: &ChildHandle) -> ExitReason {
    let until = std::time::Instant::now() + LIMIT;
    loop {
        if let Some(reason) = handle.exit_reason() {
            return reason;
        }
        assert!(std::time::Instant::now() < until, "the actor did not exit");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A gate a hook or handler waits on: `entered` is signalled on entry,
/// `release` lets it go on.
struct Gate {
    entered: Sender<()>,
    release: Receiver<()>,
}
impl Gate {
    fn new() -> (Self, Receiver<()>, Sender<()>) {
        let (entered, entered_rx) = channel();
        let (release_tx, release) = channel();
        (Self { entered, release }, entered_rx, release_tx)
    }
    fn pass(&self) {
        self.entered.send(()).unwrap();
        let _ = self.release.recv_timeout(LIMIT);
    }
}

#[derive(Default)]
struct Log {
    stopped_ran: AtomicBool,
    stopped_done: AtomicBool,
    pings: AtomicUsize,
}

/// Where the test wedges the actor and what it does when let go.
#[derive(Default)]
struct Plan {
    started: Option<Gate>,
    started_panics: bool,
    stopped: Option<Gate>,
    stopped_panics: bool,
}

struct Hold {
    gate: Gate,
    panic: bool,
}
impl Message for Hold {
    type Result = ();
}
struct Ping;
impl Message for Ping {
    type Result = ();
}

#[cfg(feature = "async")]
mod tasks_mode {
    use super::*;
    use crate::tasks::{Actor, ActorStart, Backend, Context, Handler};

    struct Wedge {
        log: Arc<Log>,
        plan: Plan,
    }
    impl Wedge {
        fn new(plan: Plan) -> (Self, Arc<Log>) {
            let log = Arc::new(Log::default());
            (
                Self {
                    log: log.clone(),
                    plan,
                },
                log,
            )
        }
    }
    impl Actor for Wedge {
        async fn started(&mut self, _: &Context<Self>) {
            if let Some(gate) = &self.plan.started {
                gate.pass();
            }
            if self.plan.started_panics {
                panic!("started() panics after the commit");
            }
        }
        async fn stopped(&mut self, _: &Context<Self>) {
            self.log.stopped_ran.store(true, Ordering::SeqCst);
            if let Some(gate) = &self.plan.stopped {
                gate.pass();
            }
            if self.plan.stopped_panics {
                panic!("stopped() panics after the commit");
            }
            self.log.stopped_done.store(true, Ordering::SeqCst);
        }
    }
    impl Handler<Hold> for Wedge {
        async fn handle(&mut self, msg: Hold, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            msg.gate.pass();
            if msg.panic {
                panic!("the handler panics after the commit");
            }
            reply.reply(());
        }
    }
    impl Handler<Ping> for Wedge {
        async fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            self.log.pings.fetch_add(1, Ordering::SeqCst);
            reply.reply(());
        }
    }

    fn runtime() -> spawned_rt::tasks::Runtime {
        spawned_rt::tasks::Runtime::new().unwrap()
    }

    /// A turn's return and a turn's panic: `Killed`, no `stopped()`, and the
    /// message queued behind the turn is never dispatched.
    #[test]
    fn a_message_turn_return_or_panic_consumes_the_bit() {
        for panic in [false, true] {
            let rt = runtime();
            rt.block_on(async {
                let (actor, log) = Wedge::new(Plan::default());
                let actor = actor.with_options(Backend::Thread).spawn().unwrap();
                let (gate, entered, release) = Gate::new();
                actor.send(Hold { gate, panic }).unwrap();
                entered.recv_timeout(LIMIT).unwrap();
                commit_only(&actor.child_handle());
                let queued = actor.request(Ping);
                release.send(()).unwrap();
                assert_eq!(
                    exit_within(&actor.child_handle()),
                    ExitReason::Killed,
                    "panic {panic}"
                );
                assert!(queued.await.is_err());
                assert_eq!(log.pings.load(Ordering::SeqCst), 0);
                assert!(!log.stopped_ran.load(Ordering::SeqCst));
            });
        }
    }

    /// A status turn's end.
    #[test]
    fn a_status_turn_end_consumes_the_bit() {
        let rt = runtime();
        rt.block_on(async {
            let (actor, log) = Wedge::new(Plan::default());
            let actor = actor.with_options(Backend::Thread).spawn().unwrap();
            let (gate, entered, release) = Gate::new();
            let status = actor.get_state(move |_: &Wedge| gate.pass());
            entered.recv_timeout(LIMIT).unwrap();
            commit_only(&actor.child_handle());
            release.send(()).unwrap();
            assert!(status.await.is_ok());
            assert_eq!(exit_within(&actor.child_handle()), ExitReason::Killed);
            assert!(!log.stopped_ran.load(Ordering::SeqCst));
        });
    }

    /// `started()` returning or panicking: exit begins without `stopped()`.
    #[test]
    fn started_return_or_panic_consumes_the_bit() {
        for panics in [false, true] {
            let rt = runtime();
            rt.block_on(async {
                let (gate, entered, release) = Gate::new();
                let (actor, log) = Wedge::new(Plan {
                    started: Some(gate),
                    started_panics: panics,
                    ..Plan::default()
                });
                let actor = actor.with_options(Backend::Thread).spawn().unwrap();
                entered.recv_timeout(LIMIT).unwrap();
                commit_only(&actor.child_handle());
                release.send(()).unwrap();
                assert_eq!(
                    exit_within(&actor.child_handle()),
                    ExitReason::Killed,
                    "panics {panics}"
                );
                assert!(!log.stopped_ran.load(Ordering::SeqCst));
            });
        }
    }

    /// `stopped()` returning or panicking: it finishes, the reason is
    /// `Killed`.
    #[test]
    fn stopped_return_or_panic_consumes_the_bit() {
        for panics in [false, true] {
            let rt = runtime();
            rt.block_on(async {
                let (gate, entered, release) = Gate::new();
                let (actor, log) = Wedge::new(Plan {
                    stopped: Some(gate),
                    stopped_panics: panics,
                    ..Plan::default()
                });
                let actor = actor.with_options(Backend::Thread).spawn().unwrap();
                actor.child_handle().stop();
                entered.recv_timeout(LIMIT).unwrap();
                commit_only(&actor.child_handle());
                release.send(()).unwrap();
                assert_eq!(
                    exit_within(&actor.child_handle()),
                    ExitReason::Killed,
                    "panics {panics}"
                );
                assert!(log.stopped_ran.load(Ordering::SeqCst));
                assert_eq!(log.stopped_done.load(Ordering::SeqCst), !panics);
            });
        }
    }

    struct Forever;
    impl Message for Forever {
        type Result = ();
    }
    impl Handler<Forever> for Wedge {
        async fn handle(&mut self, _: Forever, _: PendingReply<'_, ()>, ctx: &Context<Self>) {
            // A non-`Normal` reason the runtime drop would keep (G1).
            ctx.stop_with_reason(ExitReason::Shutdown(None));
            std::future::pending::<()>().await;
        }
    }

    /// The runtime drop's swap: a kill committed on a turn that never
    /// returns makes the reason `Killed`, over the `Shutdown` the actor
    /// requested (which a drop alone would keep).
    #[test]
    fn the_runtime_drop_swap_consumes_the_bit() {
        for kill in [false, true] {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let handle = rt.block_on(async {
                let (actor, _log) = Wedge::new(Plan::default());
                let actor = actor.spawn();
                actor.send(Forever).unwrap();
                // Let the turn begin and suspend.
                for _ in 0..100 {
                    spawned_rt::tasks::yield_now().await;
                    if actor.exit_reason().is_none()
                        && actor
                            .child_handle()
                            .signal_target()
                            .meta
                            .activity()
                            .read()
                            .is_some_and(|r| r.is_open() && r.turn() >= 2)
                    {
                        break;
                    }
                }
                let handle = actor.child_handle();
                if kill {
                    commit_only(&handle);
                }
                handle
            });
            drop(rt);
            let expected = if kill {
                ExitReason::Killed
            } else {
                ExitReason::Shutdown(None)
            };
            assert_eq!(exit_within(&handle), expected, "kill {kill}");
        }
    }
}

mod threads_mode {
    use super::*;
    use crate::threads::{Actor, ActorStart, Context, Handler};

    struct Wedge {
        log: Arc<Log>,
        plan: Plan,
    }
    impl Wedge {
        fn new(plan: Plan) -> (Self, Arc<Log>) {
            let log = Arc::new(Log::default());
            (
                Self {
                    log: log.clone(),
                    plan,
                },
                log,
            )
        }
    }
    impl Actor for Wedge {
        fn started(&mut self, _: &Context<Self>) {
            if let Some(gate) = &self.plan.started {
                gate.pass();
            }
            if self.plan.started_panics {
                panic!("started() panics after the commit");
            }
        }
        fn stopped(&mut self, _: &Context<Self>) {
            self.log.stopped_ran.store(true, Ordering::SeqCst);
            if let Some(gate) = &self.plan.stopped {
                gate.pass();
            }
            if self.plan.stopped_panics {
                panic!("stopped() panics after the commit");
            }
            self.log.stopped_done.store(true, Ordering::SeqCst);
        }
    }
    impl Handler<Hold> for Wedge {
        fn handle(&mut self, msg: Hold, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            msg.gate.pass();
            if msg.panic {
                panic!("the handler panics after the commit");
            }
            reply.reply(());
        }
    }
    impl Handler<Ping> for Wedge {
        fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            self.log.pings.fetch_add(1, Ordering::SeqCst);
            reply.reply(());
        }
    }

    #[test]
    fn a_message_turn_return_or_panic_consumes_the_bit() {
        for panic in [false, true] {
            let (actor, log) = Wedge::new(Plan::default());
            let actor = actor.spawn();
            let (gate, entered, release) = Gate::new();
            actor.send(Hold { gate, panic }).unwrap();
            entered.recv_timeout(LIMIT).unwrap();
            commit_only(&actor.child_handle());
            actor.send(Ping).unwrap();
            release.send(()).unwrap();
            assert_eq!(
                exit_within(&actor.child_handle()),
                ExitReason::Killed,
                "panic {panic}"
            );
            assert_eq!(log.pings.load(Ordering::SeqCst), 0);
            assert!(!log.stopped_ran.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn a_status_turn_end_consumes_the_bit() {
        let (actor, log) = Wedge::new(Plan::default());
        let actor = actor.spawn();
        let (gate, entered, release) = Gate::new();
        // A threads-mode `get_state` waits for its answer.
        let caller = actor.clone();
        let status = std::thread::spawn(move || {
            caller.get_state(move |_: &Wedge| gate.pass()).into_result()
        });
        entered.recv_timeout(LIMIT).unwrap();
        commit_only(&actor.child_handle());
        release.send(()).unwrap();
        let answer = status.join().unwrap();
        assert!(answer.is_ok(), "{answer:?}");
        assert_eq!(exit_within(&actor.child_handle()), ExitReason::Killed);
        assert!(!log.stopped_ran.load(Ordering::SeqCst));
    }

    #[test]
    fn started_return_or_panic_consumes_the_bit() {
        for panics in [false, true] {
            let (gate, entered, release) = Gate::new();
            let (actor, log) = Wedge::new(Plan {
                started: Some(gate),
                started_panics: panics,
                ..Plan::default()
            });
            let actor = actor.spawn();
            entered.recv_timeout(LIMIT).unwrap();
            commit_only(&actor.child_handle());
            release.send(()).unwrap();
            assert_eq!(
                exit_within(&actor.child_handle()),
                ExitReason::Killed,
                "panics {panics}"
            );
            assert!(!log.stopped_ran.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn stopped_return_or_panic_consumes_the_bit() {
        for panics in [false, true] {
            let (gate, entered, release) = Gate::new();
            let (actor, log) = Wedge::new(Plan {
                stopped: Some(gate),
                stopped_panics: panics,
                ..Plan::default()
            });
            let actor = actor.spawn();
            actor.child_handle().stop();
            entered.recv_timeout(LIMIT).unwrap();
            commit_only(&actor.child_handle());
            release.send(()).unwrap();
            assert_eq!(
                exit_within(&actor.child_handle()),
                ExitReason::Killed,
                "panics {panics}"
            );
            assert!(log.stopped_ran.load(Ordering::SeqCst));
            assert_eq!(log.stopped_done.load(Ordering::SeqCst), !panics);
        }
    }
}

/// Kill eligibility is the watchdog's own observation between two reads,
/// never measured from a pass's `now`: a pass whose `now` was taken long
/// before it read the actor (a delayed pass) followed at once by another
/// must not kill (I9: seen open for the full `kill_after`).
mod eligibility {
    use super::*;
    use crate::introspection::watchdog::{ReportAction, Sampler, WatchdogConfig};
    use crate::introspection::{Limit, StallLimits};
    use crate::threads::{Actor, ActorStart, Context, Handler};

    const KILL_AFTER: Duration = Duration::from_millis(300);

    /// Killed by its own limit only (the sampler sees every actor of the
    /// test process, and kills nothing else).
    struct Sampled;
    impl Actor for Sampled {
        const STALL: StallLimits = StallLimits::INHERIT.kill_after(Limit::At(KILL_AFTER));
    }
    impl Handler<Hold> for Sampled {
        fn handle(&mut self, msg: Hold, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            msg.gate.pass();
            reply.reply(());
        }
    }

    #[test]
    fn a_delayed_pass_never_shortens_kill_eligibility() {
        let actor = Sampled.spawn();
        let (gate, entered, release) = Gate::new();
        actor.send(Hold { gate, panic: false }).unwrap();
        entered.recv_timeout(LIMIT).unwrap();
        let id = actor.id();
        let committed = |reports: &[crate::introspection::watchdog::StallReport]| {
            reports
                .iter()
                .any(|r| r.actor_id == Some(id) && r.action == ReportAction::KillCommitted)
        };
        let mut sampler = Sampler::new(
            WatchdogConfig::new()
                .long_poll(None)
                .long_turn(None)
                .long_mailbox(None)
                .starvation(None),
        );
        // A pass that took `now` ten seconds before reading the actor, then
        // one right after it: seen open for about no time, not ten seconds.
        let stale = crate::Instant::now() - Duration::from_secs(10);
        assert!(!committed(&sampler.pass(stale, None)));
        assert!(!committed(&sampler.pass(crate::Instant::now(), None)));
        assert!(sampler.kills.is_empty());
        let handle = actor.child_handle();
        let slot = handle.signal_target().meta.activity();
        assert!(!slot.read().unwrap().kill_pending());
        // Seen open for the type's `kill_after`: killed.
        std::thread::sleep(KILL_AFTER + Duration::from_millis(50));
        assert!(committed(&sampler.pass(crate::Instant::now(), None)));
        for notice in sampler.kills.drain(..) {
            notice.notify();
        }
        release.send(()).unwrap();
        assert_eq!(exit_within(&actor.child_handle()), ExitReason::Killed);
    }
}

/// The runtime drop's swap consumes a committed kill: `Killed` is recorded
/// before D, but its notification (here a waker registered through
/// `ctx.stopping()`) runs only after every caller is answered.
#[cfg(feature = "async")]
mod drop_notice {
    use super::*;
    use crate::reply::{Deadline, ReplyReceiver};
    use crate::tasks::{Actor, ActorStart, Context, Handler};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::task::{Wake, Waker};

    type Parked = Pin<Box<dyn Future<Output = ()> + Send>>;

    /// The queued request's receiver, and whether it was answered when the
    /// waker ran.
    static QUEUED: Mutex<Option<ReplyReceiver<()>>> = Mutex::new(None);
    static ANSWERED_AT_WAKE: Mutex<Option<bool>> = Mutex::new(None);
    /// The registered `stopping()` futures (kept registered past the turn).
    static PARKED: Mutex<Vec<Parked>> = Mutex::new(Vec::new());

    struct Probe;
    impl Wake for Probe {
        fn wake(self: Arc<Self>) {
            let answered = QUEUED
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_mut()
                .is_some_and(|rx| rx.try_recv().is_some());
            ANSWERED_AT_WAKE
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_or_insert(answered);
        }
    }

    struct Parks;
    impl Actor for Parks {}
    struct Park;
    impl Message for Park {
        type Result = ();
    }
    impl Handler<Park> for Parks {
        async fn handle(&mut self, _: Park, _: PendingReply<'_, ()>, ctx: &Context<Self>) {
            let mut stopping: Parked = Box::pin(ctx.stopping());
            let waker = Waker::from(Arc::new(Probe));
            let polled = stopping
                .as_mut()
                .poll(&mut std::task::Context::from_waker(&waker));
            assert!(polled.is_pending());
            PARKED
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(stopping);
            std::future::pending::<()>().await;
        }
    }
    impl Handler<Ping> for Parks {
        async fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            reply.reply(());
        }
    }

    #[test]
    fn the_drop_swap_notifies_after_every_caller_is_answered() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = rt.block_on(async {
            let actor = Parks.spawn();
            actor.send(Park).unwrap();
            for _ in 0..100 {
                spawned_rt::tasks::yield_now().await;
                if PARKED.lock().unwrap_or_else(|p| p.into_inner()).len() == 1 {
                    break;
                }
            }
            let queued = actor.send_request(Ping, Deadline::Never).unwrap();
            *QUEUED.lock().unwrap_or_else(|p| p.into_inner()) = Some(queued);
            let handle = actor.child_handle();
            commit_only(&handle);
            handle
        });
        drop(rt);
        assert_eq!(exit_within(&handle), ExitReason::Killed);
        assert_eq!(
            *ANSWERED_AT_WAKE.lock().unwrap_or_else(|p| p.into_inner()),
            Some(true),
            "the kill's waker ran before the queued caller was answered"
        );
        PARKED.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }
}

/// A panic's diagnostics (the payload's destructor, the subscriber) run
/// after the activity ended: a kill tried while they run finds the word
/// closed and commits nothing, so the reason stays `Panic` (and `stopped()`
/// is not skipped by a kill). The payload's destructor holds a gate while
/// the test tries the commit.
mod panic_diagnostics {
    use super::*;

    /// A panic payload whose destructor waits on a gate.
    struct Payload(Gate);
    impl Drop for Payload {
        fn drop(&mut self) {
            self.0.pass();
        }
    }

    struct PanicWith(Gate);
    impl Message for PanicWith {
        type Result = ();
    }

    /// While the payload drops: the activity is not open and a commit on
    /// the last read is refused.
    fn try_kill_during_diagnostics(handle: &ChildHandle, entered: &Receiver<()>) {
        entered.recv_timeout(LIMIT).unwrap();
        let slot = handle.signal_target().meta.activity();
        let read = slot.read().expect("uncontended read");
        assert!(
            !read.is_open(),
            "the activity is still open in the diagnostics"
        );
        assert!(slot.commit_kill(&read).is_err());
    }

    fn panic_reason(reason: &ExitReason) -> bool {
        matches!(reason, ExitReason::Panic(_))
    }

    #[cfg(feature = "async")]
    mod tasks_mode {
        use super::*;
        use crate::tasks::{Actor, ActorStart, Backend, Context, Handler};

        struct Panics {
            in_stopped: Option<Gate>,
            stopped_ran: Arc<AtomicBool>,
        }
        impl Actor for Panics {
            async fn stopped(&mut self, _: &Context<Self>) {
                self.stopped_ran.store(true, Ordering::SeqCst);
                if let Some(gate) = self.in_stopped.take() {
                    std::panic::panic_any(Payload(gate));
                }
            }
        }
        impl Handler<PanicWith> for Panics {
            async fn handle(&mut self, msg: PanicWith, _: PendingReply<'_, ()>, _: &Context<Self>) {
                std::panic::panic_any(Payload(msg.0));
            }
        }

        #[test]
        fn a_handler_panic_ends_the_turn_before_its_diagnostics() {
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            rt.block_on(async {
                let stopped_ran = Arc::new(AtomicBool::new(false));
                let actor = Panics {
                    in_stopped: None,
                    stopped_ran: stopped_ran.clone(),
                }
                .with_options(Backend::Thread)
                .spawn()
                .unwrap();
                let (gate, entered, release) = Gate::new();
                actor.send(PanicWith(gate)).unwrap();
                try_kill_during_diagnostics(&actor.child_handle(), &entered);
                release.send(()).unwrap();
                assert!(panic_reason(&exit_within(&actor.child_handle())));
                assert!(stopped_ran.load(Ordering::SeqCst));
            });
        }

        #[test]
        fn a_stopped_panic_ends_the_hook_before_its_diagnostics() {
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            rt.block_on(async {
                let (gate, entered, release) = Gate::new();
                let actor = Panics {
                    in_stopped: Some(gate),
                    stopped_ran: Arc::new(AtomicBool::new(false)),
                }
                .with_options(Backend::Thread)
                .spawn()
                .unwrap();
                actor.child_handle().stop();
                try_kill_during_diagnostics(&actor.child_handle(), &entered);
                release.send(()).unwrap();
                assert!(panic_reason(&exit_within(&actor.child_handle())));
            });
        }

        /// A panic payload that records its destruction.
        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        /// A `ctx.stopping()` waker recording whether the payload was
        /// already disposed when it ran.
        struct SeesDropped {
            dropped: Arc<AtomicBool>,
            seen: Arc<std::sync::Mutex<Option<bool>>>,
        }
        impl std::task::Wake for SeesDropped {
            fn wake(self: Arc<Self>) {
                let dropped = self.dropped.load(Ordering::SeqCst);
                self.seen
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get_or_insert(dropped);
            }
        }

        type Parked = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

        struct PanicAfterKill {
            gate: Gate,
            dropped: Arc<AtomicBool>,
            seen: Arc<std::sync::Mutex<Option<bool>>>,
            parked: Arc<std::sync::Mutex<Vec<Parked>>>,
        }
        impl Message for PanicAfterKill {
            type Result = ();
        }
        impl Handler<PanicAfterKill> for Panics {
            async fn handle(
                &mut self,
                msg: PanicAfterKill,
                _: PendingReply<'_, ()>,
                ctx: &Context<Self>,
            ) {
                let mut stopping: Parked = Box::pin(ctx.stopping());
                let waker = std::task::Waker::from(Arc::new(SeesDropped {
                    dropped: msg.dropped.clone(),
                    seen: msg.seen.clone(),
                }));
                let polled = stopping
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(&waker));
                assert!(polled.is_pending());
                // Registered past the turn (an unwinding turn drops its
                // locals before the end swap).
                msg.parked
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(stopping);
                msg.gate.pass();
                std::panic::panic_any(Dropped(msg.dropped));
            }
        }

        /// A kill committed (CAS only) before the handler panics: the end
        /// swap consumes and records it, and its notification (a waker of
        /// `ctx.stopping()`) runs only once the panic payload is disposed.
        #[test]
        fn a_kill_notice_runs_after_the_panic_payload_is_disposed() {
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            rt.block_on(async {
                let actor = Panics {
                    in_stopped: None,
                    stopped_ran: Arc::new(AtomicBool::new(false)),
                }
                .with_options(Backend::Thread)
                .spawn()
                .unwrap();
                let (gate, entered, release) = Gate::new();
                let seen = Arc::new(std::sync::Mutex::new(None));
                let parked = Arc::new(std::sync::Mutex::new(Vec::new()));
                actor
                    .send(PanicAfterKill {
                        gate,
                        dropped: Arc::new(AtomicBool::new(false)),
                        seen: seen.clone(),
                        parked: parked.clone(),
                    })
                    .unwrap();
                entered.recv_timeout(LIMIT).unwrap();
                commit_only(&actor.child_handle());
                release.send(()).unwrap();
                assert_eq!(exit_within(&actor.child_handle()), ExitReason::Killed);
                assert_eq!(
                    *seen.lock().unwrap_or_else(|p| p.into_inner()),
                    Some(true),
                    "the kill's waker ran before the panic payload was disposed"
                );
                parked.lock().unwrap_or_else(|p| p.into_inner()).clear();
            });
        }
    }

    mod threads_mode {
        use super::*;
        use crate::threads::{Actor, ActorStart, Context, Handler};

        struct Panics {
            in_started: Option<Gate>,
            in_stopped: Option<Gate>,
            stopped_ran: Arc<AtomicBool>,
        }
        impl Panics {
            fn new() -> Self {
                Self {
                    in_started: None,
                    in_stopped: None,
                    stopped_ran: Arc::new(AtomicBool::new(false)),
                }
            }
        }
        impl Actor for Panics {
            fn started(&mut self, _: &Context<Self>) {
                if let Some(gate) = self.in_started.take() {
                    std::panic::panic_any(Payload(gate));
                }
            }
            fn stopped(&mut self, _: &Context<Self>) {
                self.stopped_ran.store(true, Ordering::SeqCst);
                if let Some(gate) = self.in_stopped.take() {
                    std::panic::panic_any(Payload(gate));
                }
            }
        }
        impl Handler<PanicWith> for Panics {
            fn handle(&mut self, msg: PanicWith, _: PendingReply<'_, ()>, _: &Context<Self>) {
                std::panic::panic_any(Payload(msg.0));
            }
        }

        #[test]
        fn a_handler_panic_ends_the_turn_before_its_diagnostics() {
            let panics = Panics::new();
            let stopped_ran = panics.stopped_ran.clone();
            let actor = panics.spawn();
            let (gate, entered, release) = Gate::new();
            actor.send(PanicWith(gate)).unwrap();
            try_kill_during_diagnostics(&actor.child_handle(), &entered);
            release.send(()).unwrap();
            assert!(panic_reason(&exit_within(&actor.child_handle())));
            assert!(stopped_ran.load(Ordering::SeqCst));
        }

        #[test]
        fn a_started_panic_ends_started_before_its_diagnostics() {
            let (gate, entered, release) = Gate::new();
            let mut panics = Panics::new();
            panics.in_started = Some(gate);
            let stopped_ran = panics.stopped_ran.clone();
            let actor = panics.spawn();
            try_kill_during_diagnostics(&actor.child_handle(), &entered);
            release.send(()).unwrap();
            assert!(panic_reason(&exit_within(&actor.child_handle())));
            assert!(!stopped_ran.load(Ordering::SeqCst));
        }

        #[test]
        fn a_stopped_panic_ends_the_hook_before_its_diagnostics() {
            let (gate, entered, release) = Gate::new();
            let mut panics = Panics::new();
            panics.in_stopped = Some(gate);
            let actor = panics.spawn();
            actor.child_handle().stop();
            try_kill_during_diagnostics(&actor.child_handle(), &entered);
            release.send(()).unwrap();
            assert!(panic_reason(&exit_within(&actor.child_handle())));
        }
    }
}
