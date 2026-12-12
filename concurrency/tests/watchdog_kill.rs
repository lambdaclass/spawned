//! The watchdog's fenced kill (`introspection` feature; docs/design/
//! introspection.md, "The fenced kill", invariant I9): with `kill_after`, an
//! activity the watchdog has itself seen open that long is killed by one CAS
//! on its activity word, which commits only on that same open activity. The
//! actor ends `Killed` when the activity returns (a kill never preempts, L3),
//! whatever way it returns: `stopped()` does not run (unless it is the
//! activity, which then finishes), nothing queued is dispatched, a panic
//! after the commit does not change the reason, links and monitors see
//! `Killed` and a supervisor restarts the child. Off by default.
//!
//! The watchdog sees every actor of the process, so the tests that run one
//! with `kill_after` hold `SERIAL` (each test's actors are gone before it
//! releases it).
#![cfg(feature = "introspection")]

use spawned_concurrency::introspection::{ReportAction, StallReport, Watchdog, WatchdogConfig};
use spawned_concurrency::message::Message;
use spawned_concurrency::{ActorId, ExitReason, PendingReply};
use std::time::Duration;

/// A watchdog config with every detector off and the kill at `kill_after`.
fn killing(kill_after: Option<Duration>) -> WatchdogConfig {
    WatchdogConfig::new()
        .long_poll(None)
        .long_turn(None)
        .long_mailbox(None)
        .starvation(None)
        .kill_after(kill_after)
}

fn of(reports: &[StallReport], id: ActorId) -> Vec<StallReport> {
    reports
        .iter()
        .filter(|r| r.actor_id == Some(id))
        .cloned()
        .collect()
}

fn kills(reports: &[StallReport]) -> Vec<&StallReport> {
    reports
        .iter()
        .filter(|r| {
            matches!(
                r.action,
                ReportAction::KillCommitted | ReportAction::KillSkipped
            )
        })
        .collect()
}

#[cfg(not(spawned_sim))]
mod real_time {
    use super::*;
    use spawned_concurrency::introspection::Detector;
    use spawned_concurrency::ChildHandle;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc as std_mpsc;
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::Instant;

    const LIMIT: Duration = Duration::from_secs(10);
    const KILL_AFTER: Duration = Duration::from_millis(40);

    static SERIAL: Mutex<()> = Mutex::new(());

    pub(super) fn serial() -> MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Check every 5 ms until a kill report (committed or skipped) about
    /// `id` comes; returns every report about `id` so far.
    pub(super) fn until_kill(watchdog: &Watchdog, id: ActorId) -> Vec<StallReport> {
        let until = Instant::now() + LIMIT;
        let mut seen = Vec::new();
        loop {
            seen.extend(of(&watchdog.check_now(), id));
            if !kills(&seen).is_empty() {
                return seen;
            }
            assert!(Instant::now() < until, "no kill; reports: {seen:#?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The final reason, waited for at most `LIMIT`.
    pub(super) fn exit_of(handle: &ChildHandle) -> ExitReason {
        let (tx, rx) = std_mpsc::channel();
        let handle = handle.clone();
        std::thread::spawn(move || {
            let _ = tx.send(handle.wait_exit_blocking());
        });
        rx.recv_timeout(LIMIT).expect("the actor did not exit")
    }

    /// The committed kill report about the activity, and nothing else.
    pub(super) fn committed(reports: &[StallReport]) -> &StallReport {
        let kills = kills(reports);
        assert_eq!(kills.len(), 1, "{reports:#?}");
        assert_eq!(kills[0].action, ReportAction::KillCommitted, "{reports:#?}");
        assert_eq!(kills[0].detector, Detector::LongTurn);
        assert!(kills[0].observed >= KILL_AFTER);
        kills[0]
    }

    /// A blocking gate: the holder signals `entered`, then waits for
    /// `release`.
    pub(super) struct Gate {
        entered: std_mpsc::Sender<()>,
        release: std_mpsc::Receiver<()>,
    }
    impl Gate {
        pub(super) fn new() -> (Self, std_mpsc::Receiver<()>, std_mpsc::Sender<()>) {
            let (entered, entered_rx) = std_mpsc::channel();
            let (release_tx, release) = std_mpsc::channel();
            (Self { entered, release }, entered_rx, release_tx)
        }
        pub(super) fn pass(&self) {
            self.entered.send(()).unwrap();
            let _ = self.release.recv_timeout(LIMIT);
        }
    }

    #[derive(Default)]
    pub(super) struct Log {
        pub(super) stopped_ran: AtomicBool,
        pub(super) stopped_done: AtomicBool,
        pub(super) pings: AtomicUsize,
    }

    pub(super) struct Hold {
        pub(super) gate: Gate,
        pub(super) stop_first: bool,
        pub(super) panic_after: bool,
    }
    impl Message for Hold {
        type Result = ();
    }
    pub(super) struct Ping;
    impl Message for Ping {
        type Result = ();
    }

    #[cfg(feature = "async")]
    mod tasks_mode {
        use super::*;
        use spawned_concurrency::introspection::{Limit, StallLimits};
        use spawned_concurrency::supervision::{ChildSpec, SupervisorConfig};
        use spawned_concurrency::system::ActorSystem;
        use spawned_concurrency::tasks::{Actor, ActorStart, Backend, Context, Handler};
        use spawned_concurrency::{Down, Exit};
        use spawned_rt::tasks::CancellationToken;

        #[derive(Default)]
        struct Plan {
            started: Option<Gate>,
            stopped: Option<Gate>,
            stopped_panics: bool,
        }

        struct Worker {
            log: Arc<Log>,
            plan: Plan,
        }
        fn worker(plan: Plan) -> (Worker, Arc<Log>) {
            let log = Arc::new(Log::default());
            (
                Worker {
                    log: log.clone(),
                    plan,
                },
                log,
            )
        }
        impl Actor for Worker {
            async fn started(&mut self, _: &Context<Self>) {
                if let Some(gate) = &self.plan.started {
                    gate.pass();
                }
            }
            async fn stopped(&mut self, _: &Context<Self>) {
                self.log.stopped_ran.store(true, Ordering::SeqCst);
                if let Some(gate) = &self.plan.stopped {
                    gate.pass();
                }
                if self.plan.stopped_panics {
                    panic!("stopped() panics after the kill");
                }
                self.log.stopped_done.store(true, Ordering::SeqCst);
            }
        }
        impl Handler<Hold> for Worker {
            async fn handle(
                &mut self,
                msg: Hold,
                reply: PendingReply<'_, ()>,
                ctx: &Context<Self>,
            ) {
                if msg.stop_first {
                    ctx.stop();
                }
                msg.gate.pass();
                if msg.panic_after {
                    panic!("the handler panics after the kill");
                }
                reply.reply(());
            }
        }
        impl Handler<Ping> for Worker {
            async fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
                self.log.pings.fetch_add(1, Ordering::SeqCst);
                reply.reply(());
            }
        }
        /// Awaits a token that only the test cancels.
        struct Await(CancellationToken, std_mpsc::Sender<()>);
        impl Message for Await {
            type Result = ();
        }
        impl Handler<Await> for Worker {
            async fn handle(&mut self, msg: Await, reply: PendingReply<'_, ()>, _: &Context<Self>) {
                msg.1.send(()).unwrap();
                msg.0.cancelled().await;
                reply.reply(());
            }
        }

        fn hold(gate: Gate) -> Hold {
            Hold {
                gate,
                stop_first: false,
                panic_after: false,
            }
        }

        /// A wedged turn, blocking a thread (`Thread`, `Blocking`) or
        /// awaiting a gate forever (`Async`): the kill commits on that turn,
        /// shows as `kill_pending`, dispatches nothing more, and the actor
        /// ends `Killed` without `stopped()` once the turn returns.
        #[test]
        fn fenced_kill_kills_the_observed_turn() {
            let _serial = serial();
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            #[cfg(feature = "metrics")]
            let before = spawned_concurrency::metrics::snapshot().watchdog_kills_total;
            for backend in [Backend::Thread, Backend::Blocking, Backend::Async] {
                let _guard = rt.enter();
                let (actor, log) = worker(Plan::default());
                let actor = actor.with_options(backend).spawn().unwrap();
                let watchdog = Watchdog::manual(killing(Some(KILL_AFTER)));
                let release: Box<dyn FnOnce()> = if backend == Backend::Async {
                    let (entered_tx, entered) = std_mpsc::channel();
                    let token = CancellationToken::new();
                    actor.send(Await(token.clone(), entered_tx)).unwrap();
                    entered.recv_timeout(LIMIT).unwrap();
                    Box::new(move || token.cancel())
                } else {
                    let (gate, entered, release) = Gate::new();
                    actor.send(hold(gate)).unwrap();
                    entered.recv_timeout(LIMIT).unwrap();
                    Box::new(move || release.send(()).unwrap())
                };
                let turn = actor.info().activity.value().unwrap().turn;
                let reports = until_kill(&watchdog, actor.id());
                let kill = committed(&reports);
                assert_eq!(kill.turn, Some(turn), "{backend:?}");
                assert!(kill
                    .message
                    .is_some_and(|m| m.ends_with("Hold") || m.ends_with("Await")));
                // Out of band: the commitment shows while the turn runs.
                let activity = actor.info().activity.value().cloned().unwrap();
                assert!(activity.kill_pending && activity.turn == turn);
                actor.send(Ping).unwrap();
                release();
                assert_eq!(
                    exit_of(&actor.child_handle()),
                    ExitReason::Killed,
                    "{backend:?}"
                );
                assert_eq!(log.pings.load(Ordering::SeqCst), 0, "{backend:?}");
                assert!(!log.stopped_ran.load(Ordering::SeqCst), "{backend:?}");
                // Gone: later checks neither kill nor report it.
                assert!(kills(&of(&watchdog.check_now(), actor.id())).is_empty());
            }
            assert_eq!(Watchdog::manual(killing(None)).stats().kills, 0);
            #[cfg(feature = "metrics")]
            assert!(spawned_concurrency::metrics::snapshot().watchdog_kills_total >= before + 3);
        }

        /// The runtime drops an actor whose killed turn never returns: the
        /// drop's swap consumes the bit (the reason is `Killed`, not the
        /// `Shutdown` it asked for).
        #[test]
        fn fenced_kill_then_runtime_drop() {
            let _serial = serial();
            struct Stuck;
            impl Message for Stuck {
                type Result = ();
            }
            impl Handler<Stuck> for Worker {
                async fn handle(&mut self, _: Stuck, _: PendingReply<'_, ()>, ctx: &Context<Self>) {
                    ctx.stop_with_reason(ExitReason::Shutdown(None));
                    std::future::pending::<()>().await;
                }
            }
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let actor = {
                let _guard = rt.enter();
                worker(Plan::default()).0.spawn()
            };
            actor.send(Stuck).unwrap();
            let watchdog = Watchdog::manual(killing(Some(KILL_AFTER)));
            let reports = until_kill(&watchdog, actor.id());
            committed(&reports);
            let handle = actor.child_handle();
            drop(actor);
            drop(rt);
            assert_eq!(exit_of(&handle), ExitReason::Killed);
        }

        /// Turns that end right at the threshold, each followed by a quick
        /// one: a kill is committed on a long turn or skipped, never lands on
        /// the next turn, and a committed one ends the actor before anything
        /// else is dispatched.
        #[test]
        fn fenced_kill_skips_a_finished_turn() {
            let _serial = serial();
            struct Nap(Duration, Arc<AtomicUsize>);
            impl Message for Nap {
                type Result = ();
            }
            impl Handler<Nap> for Worker {
                async fn handle(
                    &mut self,
                    msg: Nap,
                    reply: PendingReply<'_, ()>,
                    _: &Context<Self>,
                ) {
                    std::thread::sleep(msg.0);
                    msg.1.fetch_add(1, Ordering::SeqCst);
                    reply.reply(());
                }
            }
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let _guard = rt.enter();
            let (actor, log) = worker(Plan::default());
            let actor = actor.with_options(Backend::Thread).spawn().unwrap();
            let naps = Arc::new(AtomicUsize::new(0));
            const ROUNDS: usize = 40;
            for _ in 0..ROUNDS {
                actor.send(Nap(KILL_AFTER, naps.clone())).unwrap();
                actor.send(Ping).unwrap();
            }
            let watchdog = Watchdog::manual(killing(Some(KILL_AFTER)));
            let mut reports = Vec::new();
            let until = Instant::now() + LIMIT * 3;
            while actor.child_handle().exit_reason().is_none()
                && log.pings.load(Ordering::SeqCst) < ROUNDS
            {
                reports.extend(of(&watchdog.check_now(), actor.id()));
                assert!(Instant::now() < until, "{reports:#?}");
                std::thread::sleep(Duration::from_millis(1));
            }
            for kill in kills(&reports) {
                assert!(
                    kill.message.is_some_and(|m| m.ends_with("Nap")),
                    "a kill on a quick turn: {kill:#?}"
                );
            }
            if kills(&reports)
                .iter()
                .any(|r| r.action == ReportAction::KillCommitted)
            {
                assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
                // The killed nap was the last turn: no ping after it.
                assert_eq!(
                    log.pings.load(Ordering::SeqCst) + 1,
                    naps.load(Ordering::SeqCst)
                );
            } else {
                actor.child_handle().stop();
                assert_eq!(exit_of(&actor.child_handle()), ExitReason::Normal);
            }
        }

        /// A kill during `started()`: exit begins when it returns, without
        /// `stopped()`. During `stopped()`: the hook finishes (or panics) and
        /// the reason is `Killed`.
        #[test]
        fn fenced_kill_during_started_and_stopped() {
            let _serial = serial();
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let _guard = rt.enter();
            let watchdog = Watchdog::manual(killing(Some(KILL_AFTER)));

            let (gate, entered, release) = Gate::new();
            let (actor, log) = worker(Plan {
                started: Some(gate),
                ..Plan::default()
            });
            let actor = actor.with_options(Backend::Thread).spawn().unwrap();
            entered.recv_timeout(LIMIT).unwrap();
            let kill = committed(&until_kill(&watchdog, actor.id())).clone();
            assert_eq!(
                kill.kind,
                Some(spawned_concurrency::introspection::ActivityKind::Started)
            );
            release.send(()).unwrap();
            assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
            assert!(!log.stopped_ran.load(Ordering::SeqCst));

            for panics in [false, true] {
                let (gate, entered, release) = Gate::new();
                let (actor, log) = worker(Plan {
                    stopped: Some(gate),
                    stopped_panics: panics,
                    ..Plan::default()
                });
                let actor = actor.with_options(Backend::Thread).spawn().unwrap();
                actor.child_handle().stop();
                entered.recv_timeout(LIMIT).unwrap();
                let kill = committed(&until_kill(&watchdog, actor.id())).clone();
                assert_eq!(
                    kill.kind,
                    Some(spawned_concurrency::introspection::ActivityKind::Stopped)
                );
                release.send(()).unwrap();
                assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
                // The running stopped() was not interrupted (L3).
                assert_eq!(log.stopped_done.load(Ordering::SeqCst), !panics);
            }
        }

        /// A self-stop before the kill, and a handler panic after it: the
        /// reason is `Killed` (a kill dominates both) and `stopped()` is
        /// skipped.
        #[test]
        fn fenced_kill_beats_handler_panic_and_self_stop() {
            let _serial = serial();
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let _guard = rt.enter();
            let watchdog = Watchdog::manual(killing(Some(KILL_AFTER)));
            for (stop_first, panic_after) in [(true, false), (false, true), (true, true)] {
                let (actor, log) = worker(Plan::default());
                let actor = actor.with_options(Backend::Thread).spawn().unwrap();
                let (gate, entered, release) = Gate::new();
                actor
                    .send(Hold {
                        gate,
                        stop_first,
                        panic_after,
                    })
                    .unwrap();
                entered.recv_timeout(LIMIT).unwrap();
                committed(&until_kill(&watchdog, actor.id()));
                release.send(()).unwrap();
                assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
                assert!(!log.stopped_ran.load(Ordering::SeqCst));
            }
        }

        /// Links and monitors see `Killed`.
        #[test]
        fn links_and_monitors_see_killed() {
            let _serial = serial();
            struct Observer(std_mpsc::Sender<(&'static str, ExitReason)>);
            impl Actor for Observer {
                async fn exit_received(&mut self, exit: Exit, _: &Context<Self>) {
                    let _ = self.0.send(("exit", exit.reason));
                }
            }
            impl Handler<Down> for Observer {
                async fn handle(&mut self, down: Down, _: PendingReply<'_, ()>, _: &Context<Self>) {
                    let _ = self.0.send(("down", down.reason));
                }
            }
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let _guard = rt.enter();
            let (actor, _log) = worker(Plan::default());
            let actor = actor.with_options(Backend::Thread).spawn().unwrap();
            let (tx, notices) = std_mpsc::channel();
            let observer = Observer(tx).spawn();
            let ctx = observer.context();
            ctx.trap_exit(true);
            ctx.link(&actor.child_handle());
            ctx.monitor(&actor.child_handle());
            let (gate, entered, release) = Gate::new();
            actor.send(hold(gate)).unwrap();
            entered.recv_timeout(LIMIT).unwrap();
            let watchdog = Watchdog::manual(killing(Some(KILL_AFTER)));
            committed(&until_kill(&watchdog, actor.id()));
            release.send(()).unwrap();
            assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
            let mut got = vec![
                notices.recv_timeout(LIMIT).unwrap(),
                notices.recv_timeout(LIMIT).unwrap(),
            ];
            got.sort_by_key(|(what, _)| *what);
            assert_eq!(
                got,
                [("down", ExitReason::Killed), ("exit", ExitReason::Killed)]
            );
            observer.child_handle().stop();
            assert_eq!(exit_of(&observer.child_handle()), ExitReason::Normal);
        }

        /// A supervisor restarts a child the watchdog killed.
        #[test]
        fn a_supervisor_restarts_the_killed_child() {
            let _serial = serial();
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            rt.block_on(async {
                let system = ActorSystem::new().unwrap();
                let group = system.thread_group("killable", 2).unwrap();
                let mut tree = system
                    .supervisor(SupervisorConfig::default().max_restarts(3))
                    .unwrap();
                let child = tree
                    .add(ChildSpec::new("worker", &group, |_| async {
                        Ok::<_, String>(worker(Plan::default()).0)
                    }))
                    .unwrap();
                let tree = tree.start().await.unwrap();
                let first = child.wait_ready().await.unwrap();
                let (gate, entered, release) = Gate::new();
                first.send(hold(gate)).unwrap();
                let id = first.id();
                let handle = first.child_handle();
                let killed = std::thread::spawn(move || {
                    entered.recv_timeout(LIMIT).unwrap();
                    let watchdog = Watchdog::manual(killing(Some(KILL_AFTER)));
                    committed(&until_kill(&watchdog, id));
                    release.send(()).unwrap();
                    exit_of(&handle)
                });
                let next = child.wait_for_generation(1).await.unwrap();
                assert_eq!(killed.join().unwrap(), ExitReason::Killed);
                assert_ne!(next.id(), id);
                assert_eq!(child.snapshot().generation, 2);
                next.request(Ping).await.unwrap();
                assert!(tree.shutdown(LIMIT).await.complete);
                assert!(system.shutdown(LIMIT).await.complete);
            });
        }

        /// Off by default: a wedged turn past every threshold is reported
        /// (D2) but never killed. A type can turn the kill off under a
        /// killing watchdog, or on under one that does not kill (also
        /// through the macro).
        #[test]
        fn kill_after_is_off_by_default_per_type_and_in_the_macro() {
            let _serial = serial();
            assert_eq!(WatchdogConfig::default().kill_after, None);
            assert_eq!(StallLimits::INHERIT.kill_after, Limit::Inherit);

            struct Spared;
            impl Actor for Spared {
                const STALL: StallLimits = StallLimits::INHERIT.kill_after(Limit::Off);
            }
            impl Handler<Hold> for Spared {
                async fn handle(
                    &mut self,
                    msg: Hold,
                    reply: PendingReply<'_, ()>,
                    _: &Context<Self>,
                ) {
                    msg.gate.pass();
                    reply.reply(());
                }
            }
            struct Doomed;
            #[spawned_concurrency::actor(stall(kill_after = "40ms"))]
            impl Doomed {}
            impl Handler<Hold> for Doomed {
                async fn handle(
                    &mut self,
                    msg: Hold,
                    reply: PendingReply<'_, ()>,
                    _: &Context<Self>,
                ) {
                    msg.gate.pass();
                    reply.reply(());
                }
            }
            assert_eq!(
                <Doomed as Actor>::STALL,
                StallLimits::INHERIT.kill_after(Limit::At(Duration::from_millis(40)))
            );

            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let _guard = rt.enter();
            /// Sample `watchdog` for four kill thresholds; its reports about `id`.
            fn sample(watchdog: &Watchdog, id: ActorId) -> Vec<StallReport> {
                let until = Instant::now() + KILL_AFTER * 4;
                let mut reports = Vec::new();
                while Instant::now() < until {
                    reports.extend(of(&watchdog.check_now(), id));
                    std::thread::sleep(Duration::from_millis(5));
                }
                reports
            }

            // The default config: reported, never killed.
            let (actor, _log) = worker(Plan::default());
            let actor = actor.with_options(Backend::Thread).spawn().unwrap();
            let (gate, entered, release) = Gate::new();
            actor.send(hold(gate)).unwrap();
            entered.recv_timeout(LIMIT).unwrap();
            let default = Watchdog::manual(WatchdogConfig::new().long_turn(Some(KILL_AFTER)));
            let reports = sample(&default, actor.id());
            assert!(reports.iter().any(|r| r.action == ReportAction::Reported));
            assert!(kills(&reports).is_empty(), "{reports:#?}");
            assert!(!actor.info().activity.value().unwrap().kill_pending);
            release.send(()).unwrap();
            actor.child_handle().stop();
            assert_eq!(exit_of(&actor.child_handle()), ExitReason::Normal);

            // A type that turns the kill off, under a killing watchdog.
            let spared = Spared.with_options(Backend::Thread).spawn().unwrap();
            let (gate, entered, release) = Gate::new();
            spared.send(hold(gate)).unwrap();
            entered.recv_timeout(LIMIT).unwrap();
            let reports = sample(&Watchdog::manual(killing(Some(KILL_AFTER))), spared.id());
            assert!(kills(&reports).is_empty(), "{reports:#?}");
            release.send(()).unwrap();
            spared.child_handle().stop();
            assert_eq!(exit_of(&spared.child_handle()), ExitReason::Normal);

            // The type's own limit under a watchdog that does not kill.
            let doomed = Doomed.with_options(Backend::Thread).spawn().unwrap();
            let (gate, entered, release) = Gate::new();
            doomed.send(hold(gate)).unwrap();
            entered.recv_timeout(LIMIT).unwrap();
            committed(&until_kill(&Watchdog::manual(killing(None)), doomed.id()));
            release.send(()).unwrap();
            assert_eq!(exit_of(&doomed.child_handle()), ExitReason::Killed);
        }
    }

    mod threads_mode {
        use super::*;
        use spawned_concurrency::threads::{Actor, ActorStart, Context, Handler};

        #[derive(Default)]
        struct Plan {
            started: Option<Gate>,
            stopped: Option<Gate>,
        }
        struct Worker {
            log: Arc<Log>,
            plan: Plan,
        }
        fn worker(plan: Plan) -> (Worker, Arc<Log>) {
            let log = Arc::new(Log::default());
            (
                Worker {
                    log: log.clone(),
                    plan,
                },
                log,
            )
        }
        impl Actor for Worker {
            fn started(&mut self, _: &Context<Self>) {
                if let Some(gate) = &self.plan.started {
                    gate.pass();
                }
            }
            fn stopped(&mut self, _: &Context<Self>) {
                self.log.stopped_ran.store(true, Ordering::SeqCst);
                if let Some(gate) = &self.plan.stopped {
                    gate.pass();
                }
                self.log.stopped_done.store(true, Ordering::SeqCst);
            }
        }
        impl Handler<Hold> for Worker {
            fn handle(&mut self, msg: Hold, reply: PendingReply<'_, ()>, ctx: &Context<Self>) {
                if msg.stop_first {
                    ctx.stop();
                }
                msg.gate.pass();
                if msg.panic_after {
                    panic!("the handler panics after the kill");
                }
                reply.reply(());
            }
        }
        impl Handler<Ping> for Worker {
            fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
                self.log.pings.fetch_add(1, Ordering::SeqCst);
                reply.reply(());
            }
        }

        /// A blocking turn of a native actor, with and without a panic
        /// after the kill.
        #[test]
        fn fenced_kill_kills_a_wedged_native_turn() {
            let _serial = serial();
            let watchdog = Watchdog::manual(killing(Some(KILL_AFTER)));
            for panic_after in [false, true] {
                let (actor, log) = worker(Plan::default());
                let actor = actor.spawn();
                let (gate, entered, release) = Gate::new();
                actor
                    .send(Hold {
                        gate,
                        stop_first: false,
                        panic_after,
                    })
                    .unwrap();
                entered.recv_timeout(LIMIT).unwrap();
                let kill = committed(&until_kill(&watchdog, actor.id())).clone();
                assert!(kill.message.is_some_and(|m| m.ends_with("Hold")));
                assert!(actor.info().activity.value().unwrap().kill_pending);
                actor.send(Ping).unwrap();
                release.send(()).unwrap();
                assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
                assert_eq!(log.pings.load(Ordering::SeqCst), 0);
                assert!(!log.stopped_ran.load(Ordering::SeqCst));
            }
        }

        #[test]
        fn fenced_kill_during_started_and_stopped() {
            let _serial = serial();
            let watchdog = Watchdog::manual(killing(Some(KILL_AFTER)));

            let (gate, entered, release) = Gate::new();
            let (actor, log) = worker(Plan {
                started: Some(gate),
                ..Plan::default()
            });
            let actor = actor.spawn();
            entered.recv_timeout(LIMIT).unwrap();
            committed(&until_kill(&watchdog, actor.id()));
            release.send(()).unwrap();
            assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
            assert!(!log.stopped_ran.load(Ordering::SeqCst));

            let (gate, entered, release) = Gate::new();
            let (actor, log) = worker(Plan {
                stopped: Some(gate),
                ..Plan::default()
            });
            let actor = actor.spawn();
            actor.child_handle().stop();
            entered.recv_timeout(LIMIT).unwrap();
            committed(&until_kill(&watchdog, actor.id()));
            release.send(()).unwrap();
            assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
            assert!(log.stopped_done.load(Ordering::SeqCst));
        }
    }

    /// A kill's notification runs user code: wakers registered through
    /// `Context::stopping()`. It runs outside the sampler lock (a waker may
    /// call `check_now` again) and, for a started watchdog, off the
    /// sampling thread (a waker that blocks stalls neither sampling nor the
    /// watchdog's drop).
    #[cfg(feature = "async")]
    mod wakers {
        use super::*;
        use spawned_concurrency::introspection::{Limit, StallLimits};
        use spawned_concurrency::tasks::{Actor, ActorStart, Backend, Context, Handler};
        use std::future::Future;
        use std::sync::OnceLock;
        use std::task::{Wake, Waker};

        /// What the woken waker does.
        type OnWake = Box<dyn Fn() + Send + Sync>;

        struct Probe(OnWake);
        impl Wake for Probe {
            fn wake(self: Arc<Self>) {
                (self.0)();
            }
        }

        /// Killed by its own limit only (the watchdogs here kill nothing
        /// else in the process).
        struct Wakes;
        impl Actor for Wakes {
            const STALL: StallLimits = StallLimits::INHERIT.kill_after(Limit::At(KILL_AFTER));
        }

        /// Poll `ctx.stopping()` once with a waker running `on_wake`, then
        /// hold the turn on the gate (the future stays registered).
        struct Park(OnWake, Gate);
        impl Message for Park {
            type Result = ();
        }
        impl Handler<Park> for Wakes {
            async fn handle(
                &mut self,
                msg: Park,
                reply: PendingReply<'_, ()>,
                ctx: &Context<Self>,
            ) {
                let Park(on_wake, gate) = msg;
                let mut stopping = Box::pin(ctx.stopping());
                let waker = Waker::from(Arc::new(Probe(on_wake)));
                let polled = stopping
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(&waker));
                assert!(polled.is_pending());
                gate.pass();
                drop(stopping);
                reply.reply(());
            }
        }

        fn quiet() -> WatchdogConfig {
            killing(None)
        }

        /// The waker calls `check_now` on the watchdog whose pass killed:
        /// it runs after the sampler lock is released, so it returns.
        #[test]
        fn a_kill_waker_may_check_again() {
            let _serial = serial();
            static WATCHDOG: OnceLock<Watchdog> = OnceLock::new();
            let watchdog = WATCHDOG.get_or_init(|| Watchdog::manual(quiet()));
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let _guard = rt.enter();
            let actor = Wakes.with_options(Backend::Thread).spawn().unwrap();
            let (woke_tx, woke) = std_mpsc::channel();
            let woke_tx = Mutex::new(woke_tx);
            let (gate, entered, release) = Gate::new();
            let on_wake: OnWake = Box::new(move || {
                let again = WATCHDOG.get().unwrap().check_now();
                let _ = woke_tx.lock().unwrap().send(again.len());
            });
            actor.send(Park(on_wake, gate)).unwrap();
            entered.recv_timeout(LIMIT).unwrap();
            let id = actor.id();
            let (done_tx, done) = std_mpsc::channel();
            std::thread::spawn(move || {
                let _ = done_tx.send(until_kill(watchdog, id));
            });
            let reports = done
                .recv_timeout(LIMIT)
                .expect("check_now deadlocked in the kill's waker");
            committed(&reports);
            woke.recv_timeout(LIMIT).expect("the waker ran");
            release.send(()).unwrap();
            assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
        }

        /// One pass kills two actors. The first one's waker blocks (then,
        /// in a second round, panics): the second actor's notice still
        /// runs, so it does not stay suspended despite its
        /// `KillCommitted` report.
        #[test]
        fn each_kill_notice_runs_on_its_own() {
            let _serial = serial();
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let _guard = rt.enter();
            for first_panics in [false, true] {
                let watchdog = Arc::new(Watchdog::manual(quiet()));
                let first = Wakes.with_options(Backend::Thread).spawn().unwrap();
                let second = Wakes.with_options(Backend::Thread).spawn().unwrap();
                assert!(first.id() < second.id(), "notices run in ActorId order");
                let (unblock_tx, unblock) = std_mpsc::channel::<()>();
                let unblock = Mutex::new(unblock);
                let on_first: OnWake = Box::new(move || {
                    if first_panics {
                        panic!("a kill's waker panics");
                    }
                    let _ = unblock.lock().unwrap().recv_timeout(LIMIT);
                });
                let (woke_tx, woke) = std_mpsc::channel();
                let woke_tx = Mutex::new(woke_tx);
                let on_second: OnWake = Box::new(move || {
                    let _ = woke_tx.lock().unwrap().send(());
                });
                let (gate, first_in, first_release) = Gate::new();
                first.send(Park(on_first, gate)).unwrap();
                first_in.recv_timeout(LIMIT).unwrap();
                let (gate, second_in, second_release) = Gate::new();
                second.send(Park(on_second, gate)).unwrap();
                second_in.recv_timeout(LIMIT).unwrap();
                // Both are first seen in one pass, so one pass kills both.
                let (ids, checker) = ((first.id(), second.id()), Arc::clone(&watchdog));
                std::thread::spawn(move || {
                    let until = Instant::now() + LIMIT;
                    while Instant::now() < until {
                        let reports = checker.check_now();
                        let committed = |id| {
                            reports.iter().any(|r| {
                                r.actor_id == Some(id) && r.action == ReportAction::KillCommitted
                            })
                        };
                        if committed(ids.0) || committed(ids.1) {
                            assert!(committed(ids.0) && committed(ids.1), "{reports:#?}");
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                });
                woke.recv_timeout(LIMIT)
                    .expect("the second actor's notice waited for the first's waker");
                unblock_tx.send(()).unwrap();
                first_release.send(()).unwrap();
                second_release.send(()).unwrap();
                for actor in [&first, &second] {
                    assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
                }
            }
        }

        /// A started watchdog: the waker blocks until released. Sampling
        /// goes on meanwhile, and dropping the watchdog returns.
        #[test]
        fn a_blocking_kill_waker_stalls_neither_sampling_nor_drop() {
            let _serial = serial();
            let watchdog = Watchdog::start(quiet().sample_every(Duration::from_millis(5))).unwrap();
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let _guard = rt.enter();
            let actor = Wakes.with_options(Backend::Thread).spawn().unwrap();
            let (woke_tx, woke) = std_mpsc::channel();
            let (unblock_tx, unblock) = std_mpsc::channel::<()>();
            let blocking = Mutex::new((woke_tx, unblock));
            let (gate, entered, release) = Gate::new();
            let on_wake: OnWake = Box::new(move || {
                let blocking = blocking.lock().unwrap();
                let _ = blocking.0.send(());
                let _ = blocking.1.recv_timeout(LIMIT);
            });
            actor.send(Park(on_wake, gate)).unwrap();
            entered.recv_timeout(LIMIT).unwrap();
            woke.recv_timeout(LIMIT).expect("the kill woke the waker");
            assert_eq!(watchdog.stats().kills, 1);
            let passes = watchdog.stats().passes;
            let until = Instant::now() + LIMIT;
            while watchdog.stats().passes < passes + 5 {
                assert!(Instant::now() < until, "sampling stalled behind the waker");
                std::thread::sleep(Duration::from_millis(5));
            }
            let (dropped_tx, dropped) = std_mpsc::channel();
            std::thread::spawn(move || {
                drop(watchdog);
                let _ = dropped_tx.send(());
            });
            dropped
                .recv_timeout(LIMIT)
                .expect("dropping the watchdog waited for the waker");
            unblock_tx.send(()).unwrap();
            release.send(()).unwrap();
            assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
        }
    }
}

/// Under the simulator: a kill-capable check changes the run, and replays
/// identically for the same seed (I12). The actor table is process-wide and
/// simulated runs of parallel tests share the process, so the runs here are
/// serialized (a kill-capable watchdog would kill another run's actors).
#[cfg(all(spawned_sim, feature = "async"))]
mod sim_mode {
    use super::*;
    use spawned_concurrency::tasks::{Actor, ActorStart, Context, Handler};
    use spawned_rt::tasks::sim;
    use std::sync::{Arc, Mutex};

    static SERIAL: Mutex<()> = Mutex::new(());

    type Outcome = (Vec<(ReportAction, Option<u64>)>, ExitReason, ExitReason);

    /// One simulated run of [`body`]: its result and its outcome.
    fn run(seed: u64) -> (sim::Outcome, Option<Outcome>) {
        let outcome = Arc::new(Mutex::new(None));
        let slot = outcome.clone();
        let result = sim::run_once(seed, None, &move |_| {
            let slot = slot.clone();
            async move {
                let got = body().await;
                *slot.lock().unwrap() = Some(got);
            }
        });
        let got = outcome.lock().unwrap().take();
        (result, got)
    }

    struct Nap(Duration);
    impl Message for Nap {
        type Result = ();
    }
    struct Node;
    impl Actor for Node {}
    impl Handler<Nap> for Node {
        async fn handle(&mut self, msg: Nap, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            spawned_rt::tasks::sleep(msg.0).await;
            reply.reply(());
        }
    }

    /// Two nodes: one takes a 10 s turn, the other short ones. A watchdog
    /// with `kill_after = 2 s` checked every virtual second kills the long
    /// turn. Returns the kill reports and both final reasons.
    async fn body() -> Outcome {
        let watchdog = Watchdog::manual(killing(Some(Duration::from_secs(2))));
        let node = Node.spawn();
        let other = Node.spawn();
        let _ = node.send(Nap(Duration::from_secs(10)));
        let mut found = Vec::new();
        for _ in 0..6 {
            let _ = other.send(Nap(Duration::from_millis(300)));
            let reports = watchdog.check_now();
            found.extend(
                kills(&of(&reports, node.id()))
                    .into_iter()
                    .map(|r| (r.action, r.turn.map(|t| t.0))),
            );
            assert!(kills(&of(&reports, other.id())).is_empty());
            spawned_rt::tasks::sleep(Duration::from_secs(1)).await;
        }
        let node_reason = node.wait_exit().await;
        other.child_handle().stop();
        let other_reason = other.wait_exit().await;
        (found, node_reason, other_reason)
    }

    /// The kill commits on the long turn (turn 2, after `started()`), the
    /// actor ends `Killed` when it returns, the other node is untouched.
    #[test]
    fn a_kill_check_kills_the_long_turn_in_virtual_time() {
        let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        for seed in 0..16 {
            let (result, outcome) = run(seed);
            assert_eq!(result.failure, None, "seed {seed}");
            let (kills, node, other) = outcome.expect("the body finished");
            assert_eq!(
                kills,
                [(ReportAction::KillCommitted, Some(2))],
                "seed {seed}"
            );
            assert_eq!(node, ExitReason::Killed, "seed {seed}");
            assert_eq!(other, ExitReason::Normal, "seed {seed}");
        }
    }

    /// The same seed gives the same tape and the same outcome.
    #[test]
    fn kill_check_replays() {
        let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        for seed in 0..16 {
            let (first, first_outcome) = run(seed);
            let (second, second_outcome) = run(seed);
            assert_eq!(first.failure, None, "seed {seed}");
            assert_eq!(second.failure, None, "seed {seed}");
            assert_eq!(first.tape, second.tape, "seed {seed}");
            assert_eq!(
                first.stats.schedule_hash, second.stats.schedule_hash,
                "seed {seed}"
            );
            assert!(first_outcome.is_some(), "seed {seed}");
            assert_eq!(first_outcome, second_outcome, "seed {seed}");
        }
    }
}
