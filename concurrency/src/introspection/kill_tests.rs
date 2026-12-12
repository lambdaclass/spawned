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
