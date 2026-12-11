//! The stall watchdog's delivery (`introspection` feature;
//! docs/design/introspection.md, "The stall watchdog", I8): a `tracing`
//! subscriber that blocks inside a `spawned::stall` event does not stop
//! sampling; reports past the channel are dropped and counted; dropping the
//! watchdog does not wait for the blocked delivery; a new watchdog is refused
//! with `DeliveryStuck` until the old delivery thread is free, and starts
//! after. Its own binary: it installs a global subscriber.
#![cfg(all(feature = "introspection", feature = "async", not(spawned_sim)))]

use spawned_concurrency::introspection::{Watchdog, WatchdogConfig, WatchdogError};
use spawned_concurrency::message::Message;
use spawned_concurrency::tasks::{Actor, ActorStart, Context, Handler};
use spawned_concurrency::PendingReply;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(10);

/// While set, a `spawned::stall` event blocks its thread.
static BLOCK: Mutex<bool> = Mutex::new(false);
static UNBLOCKED: Condvar = Condvar::new();
static BLOCKED_IN_EVENT: AtomicUsize = AtomicUsize::new(0);

/// A minimal subscriber: only events, no spans.
struct Blocking;
impl tracing::Subscriber for Blocking {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target() != "spawned::stall" {
            return;
        }
        let mut block = BLOCK.lock().unwrap();
        if *block {
            BLOCKED_IN_EVENT.fetch_add(1, Ordering::SeqCst);
            while *block {
                block = UNBLOCKED.wait(block).unwrap();
            }
            BLOCKED_IN_EVENT.fetch_sub(1, Ordering::SeqCst);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn set_block(on: bool) {
    *BLOCK.lock().unwrap() = on;
    UNBLOCKED.notify_all();
}

fn until(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + LIMIT;
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

struct Hold;
impl Message for Hold {
    type Result = ();
}
static RELEASE: AtomicBool = AtomicBool::new(false);

struct Worker;
impl Actor for Worker {}
impl Handler<Hold> for Worker {
    async fn handle(&mut self, _: Hold, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        until("release", || RELEASE.load(Ordering::SeqCst));
        reply.reply(());
    }
}

#[test]
fn delivery_blocked_sampling_continues_and_restart_waits_for_it() {
    tracing::subscriber::set_global_default(Blocking).unwrap();
    set_block(true);
    let rt = spawned_rt::tasks::Runtime::new().unwrap();
    // Eight stalled actors: 24 reports (1x, 2x, 4x each) against a channel
    // of 2, so reports are dropped while delivery is blocked.
    let actors: Vec<_> = (0..8)
        .map(|_| {
            let actor = Worker
                .with_options(spawned_concurrency::tasks::Backend::Thread)
                .spawn()
                .unwrap();
            let _ = actor.send(Hold);
            actor
        })
        .collect();
    let config = WatchdogConfig::new()
        .sample_every(Duration::from_millis(2))
        .long_turn(Some(Duration::from_millis(5)))
        .long_poll(None)
        .long_mailbox(None)
        .starvation(None)
        .report_capacity(2);
    let watchdog = Watchdog::start(config.clone()).unwrap();
    until("delivery to block", || {
        BLOCKED_IN_EVENT.load(Ordering::SeqCst) == 1
    });
    let passes = watchdog.stats().passes;
    until("sampling to continue", || {
        watchdog.stats().passes >= passes + 20
    });
    until("drops", || watchdog.stats().reports_dropped > 0);
    let stats = watchdog.stats();
    assert!(stats.reports > stats.reports_dropped, "{stats:?}");

    // Drop does not wait on the blocked delivery thread.
    let started = Instant::now();
    drop(watchdog);
    assert!(started.elapsed() < Duration::from_secs(2));
    match Watchdog::start(config.clone()) {
        Err(WatchdogError::DeliveryStuck { blocked_for }) => {
            assert!(blocked_for > Duration::ZERO)
        }
        other => panic!("expected DeliveryStuck, got {other:?}"),
    }

    // Once the subscriber returns, the old thread drains its two queued
    // reports and exits; a new watchdog starts.
    set_block(false);
    let end = Instant::now() + LIMIT;
    let again = loop {
        match Watchdog::start(config.clone()) {
            Ok(watchdog) => break watchdog,
            Err(WatchdogError::DeliveryStuck { .. }) if Instant::now() < end => {}
            other => panic!("restart: {other:?}"),
        }
    };
    drop(again);
    RELEASE.store(true, Ordering::SeqCst);
    for actor in actors {
        actor.child_handle().stop();
        rt.block_on(actor.join());
    }
}
