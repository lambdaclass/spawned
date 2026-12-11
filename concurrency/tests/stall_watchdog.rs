//! The stall watchdog (`introspection` feature; docs/design/introspection.md,
//! "The stall watchdog", invariant I8): each detector reports within its
//! threshold plus two samples, names the actor, its activity and message,
//! repeats at 2x and 4x, ends when the stall is over, and stays silent under
//! its threshold. D1 applies only to actors polled on a shared async worker.
//! Under the simulator a manual watchdog's `check_now` is deterministic and
//! leaves the decision tape unchanged.
#![cfg(feature = "introspection")]

use spawned_concurrency::introspection::{ReportAction, StallReport, Watchdog, WatchdogConfig};
use spawned_concurrency::message::Message;
use spawned_concurrency::{ActorId, PendingReply};
use std::time::Duration;

/// A watchdog config with every detector off; tests turn on the ones they
/// check.
fn quiet() -> WatchdogConfig {
    WatchdogConfig::new()
        .long_poll(None)
        .long_turn(None)
        .long_mailbox(None)
        .starvation(None)
}

fn of(reports: &[StallReport], id: ActorId) -> Vec<StallReport> {
    reports
        .iter()
        .filter(|r| r.actor_id == Some(id))
        .cloned()
        .collect()
}

#[cfg(not(spawned_sim))]
mod real_time {
    use super::*;
    use spawned_concurrency::introspection::Detector;
    use std::sync::mpsc as std_mpsc;
    use std::time::Instant;

    const LIMIT: Duration = Duration::from_secs(10);

    /// Sample every 5 ms until `found` holds for the reports so far about
    /// `id`; returns them.
    pub(super) fn watch_until(
        watchdog: &Watchdog,
        id: ActorId,
        found: impl Fn(&[StallReport]) -> bool,
    ) -> Vec<StallReport> {
        let until = Instant::now() + LIMIT;
        let mut seen = Vec::new();
        loop {
            seen.extend(of(&watchdog.check_now(), id));
            if found(&seen) {
                return seen;
            }
            assert!(Instant::now() < until, "timed out; reports: {seen:#?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub(super) fn has(detector: Detector, action: ReportAction) -> impl Fn(&[StallReport]) -> bool {
        move |reports| {
            reports
                .iter()
                .any(|r| r.detector == detector && r.action == action)
        }
    }

    /// Hold a turn on its thread until released.
    pub(super) struct Hold {
        pub(super) entered: std_mpsc::Sender<()>,
        pub(super) release: std_mpsc::Receiver<()>,
    }
    impl Message for Hold {
        type Result = ();
    }

    pub(super) type Pipe = (std_mpsc::Sender<()>, std_mpsc::Receiver<()>);
    pub(super) fn gate() -> (Pipe, Pipe) {
        (std_mpsc::channel(), std_mpsc::channel())
    }

    #[cfg(feature = "async")]
    mod tasks_mode {
        use super::*;
        use spawned_concurrency::introspection::{Limit, StallLimits};
        use spawned_concurrency::tasks::{Actor, ActorStart, Backend, Context, Handler};

        struct Ping;
        impl Message for Ping {
            type Result = ();
        }

        /// Holds its thread in `Hold`; awaits in `Nap`.
        struct Worker;
        impl Actor for Worker {}
        impl Handler<Hold> for Worker {
            async fn handle(&mut self, msg: Hold, reply: PendingReply<'_, ()>, _: &Context<Self>) {
                msg.entered.send(()).unwrap();
                let _ = msg.release.recv_timeout(LIMIT);
                reply.reply(());
            }
        }
        impl Handler<Ping> for Worker {
            async fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
                reply.reply(());
            }
        }
        struct Nap(Duration);
        impl Message for Nap {
            type Result = ();
        }
        impl Handler<Nap> for Worker {
            async fn handle(&mut self, msg: Nap, reply: PendingReply<'_, ()>, _: &Context<Self>) {
                spawned_rt::tasks::sleep(msg.0).await;
                reply.reply(());
            }
        }

        #[test]
        fn long_turn_across_awaits_reports_repeats_and_ends() {
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let actor = rt.block_on(async { Worker.start().await.unwrap() });
            let watchdog = Watchdog::manual(quiet().long_turn(Some(Duration::from_millis(60))));
            let _ = actor.send(Nap(Duration::from_millis(1500)));
            let reports = watch_until(
                &watchdog,
                actor.id(),
                has(Detector::LongTurn, ReportAction::Ended),
            );
            let reported: Vec<_> = reports
                .iter()
                .filter(|r| r.action == ReportAction::Reported)
                .collect();
            assert_eq!(
                reported.iter().map(|r| r.multiple).collect::<Vec<_>>(),
                [1, 2, 4],
                "{reports:#?}"
            );
            let first = reported[0];
            assert!(first.observed >= Duration::from_millis(60));
            assert_eq!(first.message, Some(std::any::type_name::<Nap>()));
            assert_eq!(
                first.kind,
                Some(spawned_concurrency::introspection::ActivityKind::MessageTurn)
            );
            assert!(first.actor_type.unwrap().ends_with("Worker"));
            // Awaiting is not a long poll.
            assert!(reports.iter().all(|r| r.detector == Detector::LongTurn));
            let end = reports.last().unwrap();
            assert_eq!(end.turn, first.turn);
            // The end names the actor too.
            assert_eq!(end.actor_type, first.actor_type);
            assert!(end.observed >= first.observed);
            actor.child_handle().stop();
            rt.block_on(actor.join());
        }

        /// D1 names the actor and its message on `Backend::Async`, and does
        /// not apply to `Backend::Thread`, where the same turn is a long turn.
        #[test]
        fn long_poll_names_actor_and_message_on_shared_workers_only() {
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let watchdog = Watchdog::manual(
                quiet()
                    .long_poll(Some(Duration::from_millis(40)))
                    .long_turn(Some(Duration::from_millis(40))),
            );
            for backend in [Backend::Async, Backend::Thread] {
                let actor =
                    rt.block_on(async { Worker.with_options(backend).start().await.unwrap() });
                let ((entered_tx, entered), (release, release_rx)) = gate();
                let _ = actor.send(Hold {
                    entered: entered_tx,
                    release: release_rx,
                });
                entered.recv_timeout(LIMIT).unwrap();
                let reports = watch_until(
                    &watchdog,
                    actor.id(),
                    has(Detector::LongTurn, ReportAction::Reported),
                );
                let reports = if backend == Backend::Async {
                    let mut more = reports;
                    more.extend(watch_until(
                        &watchdog,
                        actor.id(),
                        has(Detector::LongPoll, ReportAction::Reported),
                    ));
                    let poll = more
                        .iter()
                        .find(|r| r.detector == Detector::LongPoll)
                        .unwrap();
                    assert_eq!(poll.message, Some(std::any::type_name::<Hold>()));
                    assert!(poll.poll.is_some(), "{poll:?}");
                    more
                } else {
                    reports
                };
                release.send(()).unwrap();
                let ended = watch_until(
                    &watchdog,
                    actor.id(),
                    has(Detector::LongTurn, ReportAction::Ended),
                );
                let all: Vec<_> = reports.iter().chain(&ended).collect();
                if backend == Backend::Thread {
                    assert!(
                        all.iter().all(|r| r.detector != Detector::LongPoll),
                        "D1 on a dedicated thread: {all:#?}"
                    );
                }
                actor.child_handle().stop();
                rt.block_on(actor.join());
            }
        }

        #[test]
        fn no_report_under_threshold() {
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let actor = rt.block_on(async { Worker.start().await.unwrap() });
            let watchdog = Watchdog::manual(
                WatchdogConfig::new()
                    .long_turn(Some(Duration::from_secs(5)))
                    .long_poll(Some(Duration::from_secs(5))),
            );
            for _ in 0..20 {
                rt.block_on(actor.request(Ping)).unwrap();
                let _ = actor.send(Nap(Duration::from_millis(2)));
                assert!(of(&watchdog.check_now(), actor.id()).is_empty());
                std::thread::sleep(Duration::from_millis(1));
            }
            actor.child_handle().stop();
            rt.block_on(actor.join());
        }

        /// The hooks are activities too.
        struct SlowHooks {
            started: Option<(std_mpsc::Sender<()>, std_mpsc::Receiver<()>)>,
            stopped: Option<(std_mpsc::Sender<()>, std_mpsc::Receiver<()>)>,
        }
        impl Actor for SlowHooks {
            async fn started(&mut self, _: &Context<Self>) {
                if let Some((entered, release)) = self.started.take() {
                    entered.send(()).unwrap();
                    let _ = release.recv_timeout(LIMIT);
                }
            }
            async fn stopped(&mut self, _: &Context<Self>) {
                if let Some((entered, release)) = self.stopped.take() {
                    entered.send(()).unwrap();
                    let _ = release.recv_timeout(LIMIT);
                }
            }
        }

        #[test]
        fn long_turn_in_started_and_stopped() {
            use spawned_concurrency::introspection::ActivityKind;
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let _guard = rt.enter();
            let watchdog = Watchdog::manual(quiet().long_turn(Some(Duration::from_millis(40))));
            let ((s_entered_tx, s_entered), (s_release, s_release_rx)) = gate();
            let ((t_entered_tx, t_entered), (t_release, t_release_rx)) = gate();
            let actor = SlowHooks {
                started: Some((s_entered_tx, s_release_rx)),
                stopped: Some((t_entered_tx, t_release_rx)),
            }
            .with_options(Backend::Thread)
            .spawn()
            .unwrap();
            s_entered.recv_timeout(LIMIT).unwrap();
            let reports = watch_until(
                &watchdog,
                actor.id(),
                has(Detector::LongTurn, ReportAction::Reported),
            );
            assert_eq!(reports[0].kind, Some(ActivityKind::Started));
            assert_eq!(reports[0].message, None);
            s_release.send(()).unwrap();
            actor.child_handle().stop();
            t_entered.recv_timeout(LIMIT).unwrap();
            let reports = watch_until(&watchdog, actor.id(), |rs| {
                rs.iter().any(|r| {
                    r.action == ReportAction::Reported && r.kind == Some(ActivityKind::Stopped)
                })
            });
            assert!(reports
                .iter()
                .any(|r| r.kind == Some(ActivityKind::Stopped)));
            t_release.send(()).unwrap();
            rt.block_on(actor.join());
            // Gone: the stall ends with the actor.
            watch_until(
                &watchdog,
                actor.id(),
                has(Detector::LongTurn, ReportAction::Ended),
            );
        }

        /// D4 with the type's own limits, set through `#[actor(stall(...))]`.
        struct Busy;
        #[spawned_concurrency::actor(stall(long_mailbox = (20, 5), long_turn = "off", long_poll = "off"))]
        impl Busy {}
        impl Handler<Hold> for Busy {
            async fn handle(&mut self, msg: Hold, reply: PendingReply<'_, ()>, _: &Context<Self>) {
                msg.entered.send(()).unwrap();
                let _ = msg.release.recv_timeout(LIMIT);
                reply.reply(());
            }
        }
        impl Handler<Ping> for Busy {
            async fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
                reply.reply(());
            }
        }

        #[test]
        fn the_actor_macro_sets_the_type_limits() {
            assert_eq!(
                <Busy as Actor>::STALL,
                StallLimits::INHERIT
                    .long_mailbox(Limit::At((20, 5)))
                    .long_turn(Limit::Off)
                    .long_poll(Limit::Off)
            );
            assert_eq!(<Worker as Actor>::STALL, StallLimits::INHERIT);
        }

        #[test]
        fn long_mailbox_reports_at_enable_and_ends_at_disable() {
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let actor = rt.block_on(async { Busy.start().await.unwrap() });
            // The defaults would report the held turn; the type turns them off.
            let watchdog = Watchdog::manual(
                WatchdogConfig::new()
                    .long_turn(Some(Duration::from_millis(1)))
                    .long_poll(Some(Duration::from_millis(1)))
                    .starvation(None),
            );
            let ((entered_tx, entered), (release, release_rx)) = gate();
            let _ = actor.send(Hold {
                entered: entered_tx,
                release: release_rx,
            });
            entered.recv_timeout(LIMIT).unwrap();
            for _ in 0..19 {
                let _ = actor.send(Ping);
            }
            std::thread::sleep(Duration::from_millis(20));
            assert!(
                of(&watchdog.check_now(), actor.id()).is_empty(),
                "under enable"
            );
            let _ = actor.send(Ping);
            let reports = watch_until(
                &watchdog,
                actor.id(),
                has(Detector::LongMailbox, ReportAction::Reported),
            );
            assert_eq!(reports.len(), 1, "{reports:#?}");
            assert_eq!(reports[0].mailbox_len, Some(20));
            assert_eq!(reports[0].message, Some(std::any::type_name::<Hold>()));
            release.send(()).unwrap();
            let reports = watch_until(
                &watchdog,
                actor.id(),
                has(Detector::LongMailbox, ReportAction::Ended),
            );
            assert!(reports[0].mailbox_len.unwrap() <= 5);
            assert!(reports.iter().all(|r| r.detector == Detector::LongMailbox));
            actor.child_handle().stop();
            rt.block_on(actor.join());
        }

        /// D3: a probe on a runtime whose only thread is blocked is reported
        /// before it runs, the same probe at 1x, 2x and 4x (one outstanding),
        /// and ends once it runs.
        #[test]
        fn starvation_reported_before_probe_runs_one_probe_outstanding() {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let handle = runtime.handle().clone();
            let ((entered_tx, entered), (release, release_rx)) = gate();
            let driver = std::thread::spawn(move || {
                runtime.block_on(async move {
                    entered_tx.send(()).unwrap();
                    // Block the runtime's only thread, then let it run tasks.
                    let _ = release_rx.recv_timeout(LIMIT);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                });
            });
            entered.recv_timeout(LIMIT).unwrap();
            let watchdog = Watchdog::manual(quiet().starvation(Some(Duration::from_millis(30))));
            watchdog.probe_runtime(handle, "probed");
            let mine = |reports: Vec<StallReport>| -> Vec<StallReport> {
                reports
                    .into_iter()
                    .filter(|r| r.group.as_deref() == Some("probed"))
                    .collect()
            };
            let until = Instant::now() + LIMIT;
            let mut seen = Vec::new();
            while seen
                .iter()
                .filter(|r: &&StallReport| r.action == ReportAction::Reported)
                .count()
                < 3
            {
                seen.extend(mine(watchdog.check_now()));
                assert!(Instant::now() < until, "{seen:#?}");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                seen.iter().map(|r| r.multiple).collect::<Vec<_>>(),
                [1, 2, 4]
            );
            assert!(seen.iter().all(|r| r.detector == Detector::Starvation));
            release.send(()).unwrap();
            loop {
                seen.extend(mine(watchdog.check_now()));
                if seen.iter().any(|r| r.action == ReportAction::Ended) {
                    break;
                }
                assert!(Instant::now() < until, "{seen:#?}");
                std::thread::sleep(Duration::from_millis(5));
            }
            driver.join().unwrap();
            // The runtime is gone: its probe never runs. Removing it stops
            // the reports.
            assert!(watchdog.remove_probe("probed"));
            assert!(!watchdog.remove_probe("probed"));
            for _ in 0..10 {
                assert!(mine(watchdog.check_now()).is_empty());
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// Two systems with a group of the same name are probed apart: a
        /// starved runtime in one does not hide the other.
        #[test]
        fn equal_group_names_in_two_systems_are_probed_apart() {
            use spawned_concurrency::system::ActorSystem;
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let _guard = rt.enter();
            let a = ActorSystem::new().unwrap();
            let b = ActorSystem::new().unwrap();
            let ga = a.async_group("same", 1).unwrap();
            let gb = b.async_group("same", 1).unwrap();
            // Block system a's only worker.
            let ((entered_tx, entered), (release, release_rx)) = gate();
            let blocker = Worker.with_options(&ga).spawn().unwrap();
            let _ = blocker.send(Hold {
                entered: entered_tx,
                release: release_rx,
            });
            entered.recv_timeout(LIMIT).unwrap();
            let healthy = Worker.with_options(&gb).spawn().unwrap();
            let watchdog = Watchdog::manual(quiet().starvation(Some(Duration::from_millis(30))));
            let ours = [Some(a.id()), Some(b.id())];
            let mine =
                |reports: Vec<StallReport>| starvation_of(reports, |r| ours.contains(&r.system));
            let mut seen = starved_until(&watchdog, &mine, |seen| !seen.is_empty());
            // Only one of the two "same" runtimes is starved: system a's.
            std::thread::sleep(Duration::from_millis(100));
            seen.extend(mine(watchdog.check_now()));
            let starved: Vec<_> = seen.iter().filter(|r| r.multiple == 1).collect();
            assert_eq!(starved.len(), 1, "{seen:#?}");
            assert_eq!(starved[0].system, Some(a.id()));
            assert_eq!(starved[0].group.as_deref(), Some("same"));
            release.send(()).unwrap();
            for actor in [blocker, healthy] {
                actor.child_handle().stop();
                rt.block_on(actor.join());
            }
            rt.block_on(async {
                assert!(a.shutdown(LIMIT).await.complete);
                assert!(b.shutdown(LIMIT).await.complete);
            });
        }

        /// The starvation reports among `reports` that `keep` selects.
        fn starvation_of(
            reports: Vec<StallReport>,
            keep: impl Fn(&StallReport) -> bool,
        ) -> Vec<StallReport> {
            reports
                .into_iter()
                .filter(|r| r.detector == Detector::Starvation && keep(r))
                .collect()
        }

        /// Sample every 5 ms until `found` holds for the reports `mine`
        /// keeps; returns them.
        fn starved_until(
            watchdog: &Watchdog,
            mine: &dyn Fn(Vec<StallReport>) -> Vec<StallReport>,
            found: impl Fn(&[StallReport]) -> bool,
        ) -> Vec<StallReport> {
            let until = Instant::now() + LIMIT;
            let mut seen = Vec::new();
            loop {
                seen.extend(mine(watchdog.check_now()));
                if found(&seen) {
                    return seen;
                }
                assert!(Instant::now() < until, "timed out; reports: {seen:#?}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn reported(reports: &[StallReport]) -> Vec<u32> {
            reports
                .iter()
                .filter(|r| r.action == ReportAction::Reported)
                .map(|r| r.multiple)
                .collect()
        }

        /// D4 repeats while the backlog grows without draining to `disable`:
        /// at 1x, 2x and 4x `enable`, then nothing more until it ends.
        #[test]
        fn long_mailbox_reports_again_at_two_and_four_times_enable() {
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let actor = rt.block_on(async { Busy.start().await.unwrap() });
            let watchdog = Watchdog::manual(quiet().long_mailbox(Some((1_000, 1))));
            let ((entered_tx, entered), (release, release_rx)) = gate();
            let _ = actor.send(Hold {
                entered: entered_tx,
                release: release_rx,
            });
            entered.recv_timeout(LIMIT).unwrap();
            let mut seen = Vec::new();
            // `Busy` sets (20, 5): 20, 40 and 80 queued.
            for (sends, multiple) in [(20, 1), (20, 2), (40, 4)] {
                for _ in 0..sends {
                    let _ = actor.send(Ping);
                }
                seen.extend(watch_until(&watchdog, actor.id(), |rs| {
                    rs.iter().any(|r| r.multiple == multiple)
                }));
            }
            for _ in 0..100 {
                let _ = actor.send(Ping);
            }
            for _ in 0..5 {
                seen.extend(of(&watchdog.check_now(), actor.id()));
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(reported(&seen), [1, 2, 4], "{seen:#?}");
            assert_eq!(
                seen.iter().map(|r| r.mailbox_len).collect::<Vec<_>>(),
                [Some(20), Some(40), Some(80)]
            );
            assert!(seen.iter().all(|r| r.detector == Detector::LongMailbox));
            release.send(()).unwrap();
            watch_until(
                &watchdog,
                actor.id(),
                has(Detector::LongMailbox, ReportAction::Ended),
            );
            actor.child_handle().stop();
            rt.block_on(actor.join());
        }

        /// D3 keys a system's runtimes by group and shard: a group named
        /// `io#0` and shard 0 of a pinned group `io` are two targets, and the
        /// report names the system.
        #[cfg(target_os = "linux")]
        #[test]
        fn a_group_named_like_a_pinned_shard_is_probed_apart() {
            use spawned_concurrency::system::ActorSystem;
            let cpus = spawned_rt::tasks::affinity::available_cpus().unwrap();
            if cpus.len() < 2 {
                eprintln!("skipped: two allowed CPUs required for a two-shard group");
                return;
            }
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let _guard = rt.enter();
            let system = ActorSystem::new().unwrap();
            let _pinned = system.pinned_group("io", cpus[..2].to_vec()).unwrap();
            let lookalike = system.async_group("io#0", 1).unwrap();
            let ((entered_tx, entered), (release, release_rx)) = gate();
            let blocker = Worker.with_options(&lookalike).spawn().unwrap();
            let _ = blocker.send(Hold {
                entered: entered_tx,
                release: release_rx,
            });
            entered.recv_timeout(LIMIT).unwrap();
            let watchdog = Watchdog::manual(quiet().starvation(Some(Duration::from_millis(30))));
            let id = system.id();
            let mine = |reports: Vec<StallReport>| starvation_of(reports, |r| r.system == Some(id));
            let mut seen = starved_until(&watchdog, &mine, |seen| !seen.is_empty());
            std::thread::sleep(Duration::from_millis(100));
            seen.extend(mine(watchdog.check_now()));
            // Only the blocked group's runtime; the pinned shards are healthy.
            let first: Vec<_> = seen.iter().filter(|r| r.multiple == 1).collect();
            assert_eq!(first.len(), 1, "{seen:#?}");
            assert_eq!(first[0].group.as_deref(), Some("io#0"));
            release.send(()).unwrap();
            let seen = starved_until(&watchdog, &mine, |seen| {
                seen.iter().any(|r| r.action == ReportAction::Ended)
            });
            let end = seen.last().unwrap();
            assert_eq!((end.system, end.group.as_deref()), (Some(id), Some("io#0")));
            blocker.child_handle().stop();
            rt.block_on(blocker.join());
            rt.block_on(async { assert!(system.shutdown(LIMIT).await.complete) });
        }

        /// A group retired by a completed shutdown is no longer probed, even
        /// while its system is kept alive (its runtime is gone, so a probe
        /// would never run).
        #[test]
        fn a_retired_group_is_not_probed() {
            use spawned_concurrency::system::ActorSystem;
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let _guard = rt.enter();
            let system = ActorSystem::new().unwrap();
            let group = system.async_group("retired", 1).unwrap();
            let actor = Worker.with_options(&group).spawn().unwrap();
            rt.block_on(actor.request(Ping)).unwrap();
            let watchdog = Watchdog::manual(quiet().starvation(Some(Duration::from_millis(20))));
            let id = system.id();
            let mine = |reports: Vec<StallReport>| {
                starvation_of(reports, |r| {
                    r.system == Some(id) || r.group.as_deref() == Some("retired")
                })
            };
            assert!(mine(watchdog.check_now()).is_empty());
            rt.block_on(async { assert!(system.shutdown(LIMIT).await.complete) });
            let mut seen = Vec::new();
            for _ in 0..20 {
                seen.extend(mine(watchdog.check_now()));
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(seen.is_empty(), "{seen:#?}");
            drop(system);
        }

        /// D3 tracks one probe per runtime: two groups on one runtime
        /// (`async_group_on`) and a `probe_runtime` name for it give one
        /// report series, naming all three and the system.
        #[test]
        fn one_runtime_under_several_names_is_reported_once() {
            use spawned_concurrency::system::ActorSystem;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let handle = runtime.handle().clone();
            let ((entered_tx, entered), (release, release_rx)) = gate();
            let (done, done_rx) = tokio::sync::oneshot::channel::<()>();
            let driver = std::thread::spawn(move || {
                runtime.block_on(async move {
                    entered_tx.send(()).unwrap();
                    // Block the runtime's only thread, then drive it until
                    // the system is shut down.
                    let _ = release_rx.recv_timeout(LIMIT);
                    let _ = done_rx.await;
                });
            });
            entered.recv_timeout(LIMIT).unwrap();
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let _guard = rt.enter();
            let system = ActorSystem::new().unwrap();
            let _a = system.async_group_on("shared-a", &handle).unwrap();
            let _b = system.async_group_on("shared-b", &handle).unwrap();
            let watchdog = Watchdog::manual(quiet().starvation(Some(Duration::from_millis(30))));
            watchdog.probe_runtime(handle.clone(), "shared-extra");
            let id = system.id();
            let mine = |reports: Vec<StallReport>| {
                starvation_of(reports, |r| {
                    r.system == Some(id)
                        || r.group.as_deref().is_some_and(|g| g.contains("shared-"))
                })
            };
            let mut seen = starved_until(&watchdog, &mine, |seen| reported(seen).len() >= 3);
            std::thread::sleep(Duration::from_millis(50));
            seen.extend(mine(watchdog.check_now()));
            assert_eq!(reported(&seen), [1, 2, 4], "{seen:#?}");
            for report in &seen {
                assert_eq!(report.system, Some(id));
                assert_eq!(
                    report.group.as_deref(),
                    Some("shared-a, shared-b, shared-extra")
                );
            }
            release.send(()).unwrap();
            let seen = starved_until(&watchdog, &mine, |seen| {
                seen.iter().any(|r| r.action == ReportAction::Ended)
            });
            assert_eq!(seen.len(), 1, "one end: {seen:#?}");
            assert_eq!(seen[0].system, Some(id));
            rt.block_on(async { assert!(system.shutdown(LIMIT).await.complete) });
            assert!(watchdog.remove_probe("shared-extra"));
            done.send(()).unwrap();
            driver.join().unwrap();
        }

        /// The threads: one started watchdog per process; dropping it lets a
        /// new one start; its sampling thread runs on its own and writes
        /// dumps.
        #[test]
        fn started_watchdog_samples_dumps_and_restarts() {
            let dir =
                std::env::temp_dir().join(format!("spawned-watchdog-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let config = quiet()
                .sample_every(Duration::from_millis(5))
                .long_turn(Some(Duration::from_millis(20)))
                .dump_dir(Some(dir.clone()));
            let watchdog = Watchdog::start(config.clone()).unwrap();
            assert!(matches!(
                Watchdog::start(config.clone()),
                Err(spawned_concurrency::introspection::WatchdogError::AlreadyRunning)
            ));
            let rt = spawned_rt::tasks::Runtime::new().unwrap();
            let actor = rt.block_on(async { Worker.start().await.unwrap() });
            let ((entered_tx, entered), (release, release_rx)) = gate();
            let _ = actor.send(Hold {
                entered: entered_tx,
                release: release_rx,
            });
            entered.recv_timeout(LIMIT).unwrap();
            let until = Instant::now() + LIMIT;
            let dumps = loop {
                let dumps: Vec<_> = std::fs::read_dir(&dir)
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .collect();
                if !dumps.is_empty() {
                    break dumps;
                }
                assert!(Instant::now() < until, "no dump; {:?}", watchdog.stats());
                std::thread::sleep(Duration::from_millis(5));
            };
            let json = std::fs::read_to_string(dumps[0].path()).unwrap();
            assert!(json.contains(&actor.id().to_string()), "{json}");
            assert!(watchdog.stats().passes > 0 && watchdog.stats().reports > 0);
            release.send(()).unwrap();
            drop(watchdog);
            let again = Watchdog::start(config).unwrap();
            drop(again);
            actor.child_handle().stop();
            rt.block_on(actor.join());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    mod threads_mode {
        use super::*;
        use spawned_concurrency::threads::{Actor, ActorStart, Context, Handler};

        struct Worker;
        impl Actor for Worker {}
        impl Handler<Hold> for Worker {
            fn handle(&mut self, msg: Hold, reply: PendingReply<'_, ()>, _: &Context<Self>) {
                msg.entered.send(()).unwrap();
                let _ = msg.release.recv_timeout(LIMIT);
                reply.reply(());
            }
        }

        /// D2 applies to native actors; D1 does not.
        #[test]
        fn long_turn_on_a_native_actor_and_no_long_poll() {
            let actor = Worker.start().unwrap();
            let watchdog = Watchdog::manual(
                quiet()
                    .long_turn(Some(Duration::from_millis(40)))
                    .long_poll(Some(Duration::from_millis(1))),
            );
            let ((entered_tx, entered), (release, release_rx)) = gate();
            let _ = actor.send(Hold {
                entered: entered_tx,
                release: release_rx,
            });
            entered.recv_timeout(LIMIT).unwrap();
            let reports = watch_until(
                &watchdog,
                actor.id(),
                has(Detector::LongTurn, ReportAction::Reported),
            );
            assert_eq!(reports[0].message, Some(std::any::type_name::<Hold>()));
            release.send(()).unwrap();
            let ended = watch_until(
                &watchdog,
                actor.id(),
                has(Detector::LongTurn, ReportAction::Ended),
            );
            assert!(reports
                .iter()
                .chain(&ended)
                .all(|r| r.detector == Detector::LongTurn));
            actor.child_handle().stop();
            actor.join();
        }
    }
}

/// Under the simulator: virtual time, no threads; `check_now` is a
/// deterministic, neutral read.
#[cfg(all(spawned_sim, feature = "async"))]
mod sim_mode {
    use super::*;
    use spawned_concurrency::tasks::{Actor, ActorStart, Context, Handler};
    use spawned_rt::tasks::sim;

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

    /// One long turn sampled every virtual second: reports at 2 s, 4 s and
    /// 8 s of observation, then its end. Returns them.
    async fn body(check: bool) -> Vec<StallReport> {
        let watchdog = Watchdog::manual(quiet().long_turn(Some(Duration::from_secs(2))));
        let node = Node.spawn();
        let other = Node.spawn();
        let _ = node.send(Nap(Duration::from_secs(10)));
        let mut reports = Vec::new();
        for _ in 0..12 {
            let _ = other.send(Nap(Duration::from_millis(300)));
            if check {
                reports.extend(of(&watchdog.check_now(), node.id()));
            }
            spawned_rt::tasks::sleep(Duration::from_secs(1)).await;
        }
        node.child_handle().stop();
        other.child_handle().stop();
        node.join().await;
        other.join().await;
        reports
    }

    #[spawned_concurrency::sim_test]
    async fn long_turn_in_virtual_time() {
        let reports = body(true).await;
        let multiples: Vec<(ReportAction, u32)> =
            reports.iter().map(|r| (r.action, r.multiple)).collect();
        assert_eq!(
            multiples,
            [
                (ReportAction::Reported, 1),
                (ReportAction::Reported, 2),
                (ReportAction::Reported, 4),
                (ReportAction::Ended, 0)
            ],
            "{reports:#?}"
        );
        assert_eq!(reports[0].observed, Duration::from_secs(2));
        assert_eq!(reports[2].observed, Duration::from_secs(8));
        assert_eq!(reports[0].message, Some(std::any::type_name::<Nap>()));
    }

    #[test]
    fn check_now_does_not_change_the_tape() {
        for seed in 0..16 {
            let without = sim::run_once(seed, None, &|_| async {
                body(false).await;
            });
            let with = sim::run_once(seed, None, &|_| async {
                body(true).await;
            });
            assert_eq!(without.failure, None, "seed {seed}");
            assert_eq!(with.failure, None, "seed {seed}");
            assert_eq!(without.tape, with.tape, "seed {seed}");
            assert_eq!(
                without.stats.schedule_hash, with.stats.schedule_hash,
                "seed {seed}"
            );
        }
    }
}
