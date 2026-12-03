//! Fresh-process introspection overhead comparison (docs/design/introspection.md,
//! "Benchmark gate"). Not a client benchmark. Build it three ways and compare
//! throughput:
//!
//! ```text
//! cargo bench -p spawned-concurrency --bench introspection_overhead -- <args>                                  # default (console on)
//! cargo bench -p spawned-concurrency --bench introspection_overhead --no-default-features --features async -- <args>  # console off
//! cargo bench -p spawned-concurrency --bench introspection_overhead --features introspection -- <args>         # tier 1 on
//! ```
//!
//! Arguments: `mode actors producers pattern seconds`, with mode `async` or
//! `threads`, pattern `send` (batches of 64 one-way sends, each closed by one
//! request that bounds the queue) or `request` (round trips). The design's matrix: both modes;
//! 1, 64 and 1,024 actors; 1 and 64 producers; both patterns.
use spawned_concurrency::{message::Message, tasks, threads};
use std::time::{Duration, Instant};

struct Work;
impl Message for Work {
    type Result = ();
}
struct Sink;
impl tasks::Actor for Sink {}
impl tasks::Handler<Work> for Sink {
    async fn handle(
        &mut self,
        _: Work,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _: &tasks::Context<Self>,
    ) {
        reply.reply(());
    }
}
impl threads::Actor for Sink {}
impl threads::Handler<Work> for Sink {
    fn handle(
        &mut self,
        _: Work,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _: &threads::Context<Self>,
    ) {
        reply.reply(());
    }
}

/// With tier 1: every accepted envelope was dispatched (the drain request
/// included), so the counters balance once the producers are done.
#[cfg(feature = "introspection")]
fn check_counts(info: spawned_concurrency::introspection::ActorInfo) {
    let counts = info.mailbox.value().copied().expect("tier 1 counters");
    assert_eq!(counts.len, 0, "{counts:?}");
    assert_eq!(counts.accepted, counts.dequeued, "{counts:?}");
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    assert!(
        args.len() >= 6,
        "mode actors producers pattern seconds (got {args:?})"
    );
    let mode = args[1].as_str();
    let actors: usize = args[2].parse().unwrap();
    let producers: usize = args[3].parse().unwrap();
    let pattern = args[4].as_str();
    let duration = Duration::from_secs(args[5].parse().unwrap());
    assert!(actors > 0 && actors <= 1024 && producers > 0 && producers <= 1024);
    assert!(duration.as_secs() > 0 && duration.as_secs() <= 60);
    assert!(
        pattern == "send" || pattern == "request",
        "pattern: send or request"
    );
    let request = pattern == "request";

    let (operations, elapsed) = if mode == "async" {
        use tasks::ActorStart;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let actors: Vec<_> = (0..actors).map(|_| Sink.spawn()).collect();
            for actor in &actors {
                actor.request(Work).await.unwrap();
            }
            let began = Instant::now();
            let deadline = began + duration;
            let mut jobs = Vec::new();
            for p in 0..producers {
                let actor = actors[p % actors.len()].clone();
                jobs.push(tokio::spawn(async move {
                    let mut n = 0u64;
                    while Instant::now() < deadline {
                        if request {
                            actor.request(Work).await.unwrap();
                            n += 1;
                        } else {
                            // A batch of sends closed by one request: the
                            // request bounds the queue (unbounded mailboxes)
                            // and keeps the clock read off the per-send cost.
                            for _ in 0..64 {
                                actor.send(Work).unwrap();
                            }
                            actor.request(Work).await.unwrap();
                            n += 65;
                        }
                    }
                    n
                }));
            }
            let mut operations = 0;
            for job in jobs {
                operations += job.await.unwrap();
            }
            // Sends are counted when handled: drain every mailbox.
            for actor in &actors {
                actor.request(Work).await.unwrap();
            }
            let elapsed = began.elapsed();
            #[cfg(feature = "introspection")]
            for actor in &actors {
                check_counts(actor.info());
            }
            for actor in &actors {
                actor.context().stop();
            }
            for actor in actors {
                actor.join().await;
            }
            (operations, elapsed)
        })
    } else {
        assert_eq!(mode, "threads");
        use threads::ActorStart;
        let actors: Vec<_> = (0..actors).map(|_| Sink.spawn()).collect();
        for actor in &actors {
            actor.request(Work).unwrap();
        }
        let began = Instant::now();
        let deadline = began + duration;
        let mut jobs = Vec::new();
        for p in 0..producers {
            let actor = actors[p % actors.len()].clone();
            jobs.push(std::thread::spawn(move || {
                let mut n = 0u64;
                while Instant::now() < deadline {
                    if request {
                        actor.request(Work).unwrap();
                        n += 1;
                    } else {
                        for _ in 0..64 {
                            actor.send(Work).unwrap();
                        }
                        actor.request(Work).unwrap();
                        n += 65;
                    }
                }
                n
            }));
        }
        let operations = jobs.into_iter().map(|job| job.join().unwrap()).sum::<u64>();
        for actor in &actors {
            actor.request(Work).unwrap();
        }
        let elapsed = began.elapsed();
        #[cfg(feature = "introspection")]
        for actor in &actors {
            check_counts(actor.info());
        }
        for actor in &actors {
            actor.context().stop();
        }
        for actor in actors {
            actor.join();
        }
        (operations, elapsed)
    };
    println!("console,introspection,mode,actors,producers,pattern,operations,seconds,operations_per_second,actor_ref_bytes");
    println!(
        "{},{},{mode},{actors},{producers},{pattern},{operations},{:.9},{:.3},{}",
        cfg!(feature = "console"),
        cfg!(feature = "introspection"),
        elapsed.as_secs_f64(),
        operations as f64 / elapsed.as_secs_f64(),
        std::mem::size_of::<tasks::ActorRef<Sink>>()
    );
}
