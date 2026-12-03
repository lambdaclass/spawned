//! Introspection tier 1 (`introspection` feature; docs/design/introspection.md,
//! "Tier 1: the activity slot"): the activity names the message and turn
//! (I2), a read is from one activity or reported contended (I2), the mailbox
//! counters follow every transition and are 0-length after D, counters never
//! decrease (I3), and `Snapshot::top`/`window` rank by them. Both modes.
#![cfg(all(feature = "introspection", not(spawned_sim)))]

use spawned_concurrency::introspection::{ActivityKind, ActorInfo, Lifecycle, MailboxCounts};
use spawned_concurrency::message::Message;
use spawned_concurrency::PendingReply;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(10);

/// Poll `info` until `pred` holds.
fn eventually(mut info: impl FnMut() -> ActorInfo, pred: impl Fn(&ActorInfo) -> bool) -> ActorInfo {
    let until = Instant::now() + LIMIT;
    loop {
        let now = info();
        if pred(&now) {
            return now;
        }
        assert!(Instant::now() < until, "timed out; last info: {now:?}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn counts(info: &ActorInfo) -> MailboxCounts {
    *info
        .mailbox
        .value()
        .expect("mailbox counters with the feature")
}

/// A turn that blocks its thread until released. `Hold` is a prefix of
/// `HoldLonger`: their tags must differ.
struct Hold {
    entered: std_mpsc::Sender<()>,
    release: std_mpsc::Receiver<()>,
}
impl Message for Hold {
    type Result = ();
}
struct HoldLonger {
    entered: std_mpsc::Sender<()>,
    release: std_mpsc::Receiver<()>,
}
impl Message for HoldLonger {
    type Result = ();
}

/// Alternating short turns: after `started()` (turn 1), `A` turns are even
/// and `B` turns odd when one sender alternates them.
struct A;
impl Message for A {
    type Result = ();
}
struct B;
impl Message for B {
    type Result = ();
}

struct Ping;
impl Message for Ping {
    type Result = ();
}

/// One side of a handshake with a held handler.
type Pipe = (std_mpsc::Sender<()>, std_mpsc::Receiver<()>);

/// The `entered` and `release` pipes of one held turn.
fn gate() -> (Pipe, Pipe) {
    (std_mpsc::channel(), std_mpsc::channel())
}

/// A reader racing a stream of alternating `A`/`B` turns: every accepted
/// read pairs a turn id with its own message (the parity rule), and turn
/// ids and counters never decrease (I2, I3). Returns the reads accepted.
fn check_reads(info: impl Fn() -> ActorInfo, done: &AtomicBool) -> usize {
    let (a, b) = (std::any::type_name::<A>(), std::any::type_name::<B>());
    let mut accepted = 0;
    let mut last_turn = 0;
    let mut last = (0, 0, 0);
    while !done.load(Ordering::Acquire) {
        let info = info();
        let m = counts(&info);
        let now = (m.accepted, m.dequeued, m.discarded);
        assert!(
            now.0 >= last.0 && now.1 >= last.1 && now.2 >= last.2,
            "a counter decreased: {now:?} after {last:?}"
        );
        last = now;
        let Some(activity) = info.activity.value() else {
            continue; // ReadContended is allowed; a mixed read is not.
        };
        accepted += 1;
        let turn = activity.turn.0;
        assert!(turn >= last_turn, "turn went back: {turn} < {last_turn}");
        last_turn = turn;
        match (activity.kind, activity.message) {
            (ActivityKind::Started, _) | (_, None) => assert!(turn <= 1, "{activity:?}"),
            (ActivityKind::MessageTurn | ActivityKind::Idle, Some(message)) => {
                let expected = if turn % 2 == 0 { a } else { b };
                assert_eq!(
                    message, expected,
                    "turn {turn} read with {message}: {activity:?}"
                );
            }
            other => panic!("unexpected activity {other:?}"),
        }
    }
    accepted
}

#[cfg(feature = "async")]
mod tasks_mode {
    use super::*;
    use spawned_concurrency::introspection::{snapshot, PollState, Rank};
    use spawned_concurrency::tasks::{Actor, ActorStart, Backend, Context, Handler};

    struct Worker;
    impl Actor for Worker {}
    impl Handler<Hold> for Worker {
        async fn handle(&mut self, msg: Hold, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            msg.entered.send(()).unwrap();
            let _ = msg.release.recv_timeout(LIMIT);
            reply.reply(());
        }
    }
    impl Handler<HoldLonger> for Worker {
        async fn handle(
            &mut self,
            msg: HoldLonger,
            reply: PendingReply<'_, ()>,
            _: &Context<Self>,
        ) {
            msg.entered.send(()).unwrap();
            let _ = msg.release.recv_timeout(LIMIT);
            reply.reply(());
        }
    }
    impl Handler<A> for Worker {
        async fn handle(&mut self, _: A, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            reply.reply(());
        }
    }
    impl Handler<B> for Worker {
        async fn handle(&mut self, _: B, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            reply.reply(());
        }
    }
    impl Handler<Ping> for Worker {
        async fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            reply.reply(());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn activity_names_the_message_and_turn() {
        // The age assertion below needs turns stamped by a running clock.
        wait_for_clock();
        for backend in [Backend::Async, Backend::Blocking, Backend::Thread] {
            let actor = Worker.with_options(backend).spawn().unwrap();
            let a = actor.clone();
            eventually(move || a.info(), |i| i.lifecycle == Lifecycle::Idle);

            let ((entered_tx, entered), (release_tx, release)) = gate();
            actor
                .send(Hold {
                    entered: entered_tx,
                    release,
                })
                .unwrap();
            entered.recv_timeout(LIMIT).unwrap();
            let activity = actor.info().activity.value().cloned().unwrap();
            assert_eq!(activity.kind, ActivityKind::MessageTurn, "{backend:?}");
            assert_eq!(activity.turn.0, 2, "started() is turn 1");
            assert_eq!(activity.message, Some(std::any::type_name::<Hold>()));
            assert!(matches!(activity.poll, Some(PollState::InPoll { .. })));
            assert!(activity.age.value().is_some(), "the clock was running");
            release_tx.send(()).unwrap();

            let ((entered_tx, entered), (release_tx, release)) = gate();
            actor
                .send(HoldLonger {
                    entered: entered_tx,
                    release,
                })
                .unwrap();
            entered.recv_timeout(LIMIT).unwrap();
            let activity = actor.info().activity.value().cloned().unwrap();
            assert_eq!(activity.turn.0, 3);
            assert_eq!(activity.message, Some(std::any::type_name::<HoldLonger>()));
            release_tx.send(()).unwrap();

            // Idle keeps the last turn and its message; no poll state.
            let a = actor.clone();
            let idle = eventually(move || a.info(), |i| i.lifecycle == Lifecycle::Idle);
            let activity = idle.activity.value().unwrap();
            assert_eq!(activity.kind, ActivityKind::Idle);
            assert_eq!(activity.turn.0, 3);
            assert_eq!(activity.message, Some(std::any::type_name::<HoldLonger>()));
            assert_eq!(activity.poll, None);

            // A status turn is an activity of its own and keeps the tag.
            let status = actor.get_status().await.unwrap();
            assert_eq!(
                status.info.activity.value().unwrap().kind,
                ActivityKind::Status
            );
            assert_eq!(status.info.activity.value().unwrap().turn.0, 4);
            assert_eq!(
                status.info.activity.value().unwrap().message,
                Some(std::any::type_name::<HoldLonger>())
            );

            actor.child_handle().stop();
            actor.join().await;
            let dead = actor.child_handle().info();
            assert!(matches!(dead.lifecycle, Lifecycle::Dead { .. }));
            assert_eq!(dead.activity.value().unwrap().kind, ActivityKind::Idle);
            assert_eq!(counts(&dead).len, 0);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn activity_fields_are_from_one_turn() {
        let actor = Worker.spawn();
        let done = Arc::new(AtomicBool::new(false));
        let reader = {
            let actor = actor.clone();
            let done = done.clone();
            std::thread::spawn(move || check_reads(move || actor.info(), &done))
        };
        for _ in 0..20_000 {
            actor.send(A).unwrap();
            actor.send(B).unwrap();
        }
        actor.request(A).await.unwrap();
        done.store(true, Ordering::Release);
        assert!(reader.join().unwrap() > 0);
        let info = actor.info();
        assert_eq!(info.activity.value().unwrap().turn.0, 1 + 40_001);
        actor.child_handle().stop();
        actor.join().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mailbox_counts_every_transition() {
        let actor = Worker.spawn();
        let a = actor.clone();
        eventually(move || a.info(), |i| i.lifecycle == Lifecycle::Idle);
        assert_eq!(
            counts(&actor.info()).accepted,
            0,
            "started() is not a mailbox item"
        );

        let ((entered_tx, entered), (release_tx, release)) = gate();
        actor
            .send(Hold {
                entered: entered_tx,
                release,
            })
            .unwrap();
        entered.recv_timeout(LIMIT).unwrap();
        for _ in 0..3 {
            actor.send(Ping).unwrap();
        }
        let c = counts(&actor.info());
        assert_eq!((c.len, c.accepted, c.dequeued, c.discarded), (3, 4, 1, 0));

        // Stop while three are queued: they are discarded at D.
        actor.child_handle().stop();
        release_tx.send(()).unwrap();
        actor.join().await;
        let c = counts(&actor.child_handle().info());
        assert_eq!(c.len, 0, "{c:?}");
        assert_eq!(c.accepted, c.dequeued + c.discarded, "{c:?}");
        assert_eq!(c.discarded, 3, "{c:?}");
        // A failed enqueue is not counted.
        assert!(actor.send(Ping).is_err());
        assert_eq!(counts(&actor.child_handle().info()).accepted, c.accepted);
    }

    /// Return once the coarse clock is running. It starts at the first spawn
    /// but writes its first value only when its thread runs, and a turn
    /// stamped before that has no age (`ClockNotStarted`) for its whole
    /// life. When this is the first test of the process to spawn, a turn
    /// could begin that early; hold probe turns until one is stamped.
    fn wait_for_clock() {
        let until = Instant::now() + LIMIT;
        loop {
            let probe = Worker.spawn();
            let ((entered_tx, entered), (release_tx, release)) = gate();
            probe
                .send(Hold {
                    entered: entered_tx,
                    release,
                })
                .unwrap();
            entered.recv_timeout(LIMIT).unwrap();
            let stamped = probe
                .info()
                .activity
                .value()
                .is_some_and(|a| a.age.value().is_some());
            release_tx.send(()).unwrap();
            probe.child_handle().stop();
            if stamped {
                return;
            }
            assert!(
                Instant::now() < until,
                "the introspection clock never started"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn top_and_window_rank_by_tier1_values() {
        // Only turns stamped by a running clock have a turn age to rank by.
        wait_for_clock();
        let busy = Worker.spawn();
        let quiet = Worker.spawn();
        let ((entered_tx, entered), (release_tx, release)) = gate();
        busy.send(Hold {
            entered: entered_tx,
            release,
        })
        .unwrap();
        entered.recv_timeout(LIMIT).unwrap();
        for _ in 0..5 {
            busy.send(Ping).unwrap();
        }
        // `spawn` does not wait for `started()`: until that turn ends, quiet
        // is in a turn and has a turn age.
        eventually(|| quiet.info(), |i| i.lifecycle == Lifecycle::Idle);
        let before = snapshot();
        // The snapshot is process-wide (other tests' actors are in it):
        // compare ours.
        let ranked: Vec<_> = before
            .top(Rank::MailboxLen, usize::MAX)
            .into_iter()
            .map(|info| info.id)
            .collect();
        let at = |id| ranked.iter().position(|r| *r == id).unwrap();
        assert!(at(busy.id()) < at(quiet.id()), "{ranked:?}");
        assert_eq!(
            counts(before.actors().find(|i| i.id == busy.id()).unwrap()).len,
            5
        );
        let turning: Vec<_> = before
            .top(Rank::TurnAge, usize::MAX)
            .into_iter()
            .map(|info| info.id)
            .collect();
        assert!(turning.contains(&busy.id()));
        assert!(
            !turning.contains(&quiet.id()),
            "idle actors have no turn age"
        );
        assert_eq!(before.top(Rank::MailboxLen, 1).len(), 1);

        release_tx.send(()).unwrap();
        busy.request(Ping).await.unwrap();
        quiet.request(Ping).await.unwrap();
        let after = snapshot();
        let grown: std::collections::HashMap<_, _> = after
            .window(&before, Rank::Dequeued, usize::MAX)
            .into_iter()
            .collect();
        assert_eq!(grown[&busy.id()], 6);
        assert_eq!(grown[&quiet.id()], 1);
        assert_eq!(after.window(&before, Rank::Dequeued, 1).len(), 1);

        for actor in [busy, quiet] {
            actor.child_handle().stop();
            actor.join().await;
        }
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
    impl Handler<HoldLonger> for Worker {
        fn handle(&mut self, msg: HoldLonger, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            msg.entered.send(()).unwrap();
            let _ = msg.release.recv_timeout(LIMIT);
            reply.reply(());
        }
    }
    impl Handler<A> for Worker {
        fn handle(&mut self, _: A, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            reply.reply(());
        }
    }
    impl Handler<B> for Worker {
        fn handle(&mut self, _: B, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            reply.reply(());
        }
    }
    impl Handler<Ping> for Worker {
        fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            reply.reply(());
        }
    }

    #[test]
    fn activity_names_the_message_and_turn() {
        let actor = Worker.spawn();
        let a = actor.clone();
        eventually(move || a.info(), |i| i.lifecycle == Lifecycle::Idle);

        let ((entered_tx, entered), (release_tx, release)) = gate();
        actor
            .send(Hold {
                entered: entered_tx,
                release,
            })
            .unwrap();
        entered.recv_timeout(LIMIT).unwrap();
        let activity = actor.info().activity.value().cloned().unwrap();
        assert_eq!(activity.kind, ActivityKind::MessageTurn);
        assert_eq!(activity.turn.0, 2);
        assert_eq!(activity.message, Some(std::any::type_name::<Hold>()));
        assert_eq!(activity.poll, None, "native turns are not polled");
        release_tx.send(()).unwrap();

        let ((entered_tx, entered), (release_tx, release)) = gate();
        actor
            .send(HoldLonger {
                entered: entered_tx,
                release,
            })
            .unwrap();
        entered.recv_timeout(LIMIT).unwrap();
        let activity = actor.info().activity.value().cloned().unwrap();
        assert_eq!(activity.turn.0, 3);
        assert_eq!(activity.message, Some(std::any::type_name::<HoldLonger>()));
        release_tx.send(()).unwrap();

        let a = actor.clone();
        let idle = eventually(move || a.info(), |i| i.lifecycle == Lifecycle::Idle);
        assert_eq!(idle.activity.value().unwrap().kind, ActivityKind::Idle);
        assert_eq!(idle.activity.value().unwrap().turn.0, 3);

        let status = actor.get_status().unwrap();
        assert_eq!(
            status.info.activity.value().unwrap().kind,
            ActivityKind::Status
        );
        actor.child_handle().stop();
        actor.join();
        assert_eq!(counts(&actor.child_handle().info()).len, 0);
    }

    #[test]
    fn activity_fields_are_from_one_turn() {
        let actor = Worker.spawn();
        let done = Arc::new(AtomicBool::new(false));
        let reader = {
            let actor = actor.clone();
            let done = done.clone();
            std::thread::spawn(move || check_reads(move || actor.info(), &done))
        };
        for _ in 0..20_000 {
            actor.send(A).unwrap();
            actor.send(B).unwrap();
        }
        actor.request(A).unwrap();
        done.store(true, Ordering::Release);
        assert!(reader.join().unwrap() > 0);
        assert_eq!(actor.info().activity.value().unwrap().turn.0, 1 + 40_001);
        actor.child_handle().stop();
        actor.join();
    }

    #[test]
    fn mailbox_counts_every_transition() {
        let actor = Worker.spawn();
        let a = actor.clone();
        eventually(move || a.info(), |i| i.lifecycle == Lifecycle::Idle);
        assert_eq!(counts(&actor.info()).accepted, 0);

        let ((entered_tx, entered), (release_tx, release)) = gate();
        actor
            .send(Hold {
                entered: entered_tx,
                release,
            })
            .unwrap();
        entered.recv_timeout(LIMIT).unwrap();
        for _ in 0..3 {
            actor.send(Ping).unwrap();
        }
        let c = counts(&actor.info());
        assert_eq!((c.len, c.accepted, c.dequeued, c.discarded), (3, 4, 1, 0));

        actor.child_handle().stop();
        release_tx.send(()).unwrap();
        actor.join();
        // The stop's wake-up marker is a mailbox item of its own here.
        let c = counts(&actor.child_handle().info());
        assert_eq!(c.len, 0, "{c:?}");
        assert_eq!(c.accepted, c.dequeued + c.discarded, "{c:?}");
        assert!(c.discarded >= 3, "{c:?}");
        assert!(actor.send(Ping).is_err());
        assert_eq!(counts(&actor.child_handle().info()).accepted, c.accepted);
    }
}
