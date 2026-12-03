//! Hot-path driver for `benchmarks/hotpath.py` (the CI instruction-count gate
//! and the manual wall-clock A/B). The script copies this file into
//! `concurrency/examples/` of both trees, so it must only use APIs that are
//! stable across releases: `#[actor]` handlers, `request()` and `send()`.
//!
//! Usage: hotpath <benchmark> <ops>   (or `list`)
//! Prints `benchmark,ops,elapsed_s`.
use spawned_concurrency::actor;
use spawned_concurrency::message::Message;
use std::time::{Duration, Instant};

pub struct Q(pub u64);
impl Message for Q {
    type Result = u64;
}
pub struct Hit(pub u64);
impl Message for Hit {
    type Result = ();
}
/// Stops the actor (the spawn benchmarks' full lifecycle).
pub struct Quit;
impl Message for Quit {
    type Result = ();
}

// Ethrex-shaped workloads (ROADMAP priority 6): the actor traffic a Spawned
// change can affect, without chain data. Shapes, not a model of Ethrex.

/// An inbound devp2p-like frame: payload sizes vary, as in RLPx.
pub struct Frame(pub Vec<u8>);
impl Message for Frame {
    type Result = ();
}
/// Ask a `PeerTable`-like actor for a request slot on some peer.
pub struct Acquire;
impl Message for Acquire {
    type Result = Option<u32>;
}
/// Return a slot taken with `Acquire`.
pub struct Release(pub u32);
impl Message for Release {
    type Result = ();
}

/// Frame sizes, cycled: from a ping to a large body, deterministic so the
/// instruction count repeats run to run.
const FRAME_SIZES: [usize; 8] = [64, 128, 512, 64, 4096, 256, 16384, 1024];
/// Peers and request slots per peer in the lease benchmark; fewer slots
/// than callers, so callers find none free and retry.
const PEERS: usize = 4;
const SLOTS_PER_PEER: u32 = 2;
const LEASE_CALLERS: u64 = 16;

mod a {
    use super::*;
    // `#[actor]` before 0.9 (the perf gate's baseline) needs these in scope.
    #[allow(unused_imports)]
    use spawned_concurrency::tasks::{Actor, Context, Handler};
    pub struct Sink(pub u64);
    #[actor]
    impl Sink {
        #[request_handler]
        async fn q(&mut self, msg: Q, _ctx: &Context<Self>) -> u64 {
            self.0 = self.0.wrapping_add(msg.0);
            self.0
        }
        #[send_handler]
        async fn hit(&mut self, msg: Hit, _ctx: &Context<Self>) {
            self.0 = self.0.wrapping_add(msg.0);
        }
        #[request_handler]
        async fn quit(&mut self, _msg: Quit, ctx: &Context<Self>) {
            ctx.stop();
        }
    }

    /// One connection's actor: cheap per-frame work, so the measurement is
    /// the queue and dispatch path plus the payload's allocation and drop.
    pub struct Conn(pub u64);
    #[actor]
    impl Conn {
        #[send_handler]
        async fn frame(&mut self, msg: Frame, _ctx: &Context<Self>) {
            let b = &msg.0;
            self.0 = self.0.wrapping_add(b.len() as u64 + b[b.len() - 1] as u64);
        }
        #[request_handler]
        async fn q(&mut self, msg: Q, _ctx: &Context<Self>) -> u64 {
            self.0.wrapping_add(msg.0)
        }
    }

    /// A peer table handing out request slots (Ethrex's lease pattern before
    /// deferred replies: a caller with no free slot retries).
    pub struct PeerTable {
        pub free: Vec<u32>,
        pub next: usize,
    }
    #[actor]
    impl PeerTable {
        #[request_handler]
        async fn acquire(&mut self, _msg: Acquire, _ctx: &Context<Self>) -> Option<u32> {
            let n = self.free.len();
            for k in 0..n {
                let peer = (self.next + k) % n;
                if self.free[peer] > 0 {
                    self.free[peer] -= 1;
                    self.next = (peer + 1) % n;
                    return Some(peer as u32);
                }
            }
            None
        }
        #[send_handler]
        async fn release(&mut self, msg: Release, _ctx: &Context<Self>) {
            self.free[msg.0 as usize] += 1;
        }
        #[request_handler]
        async fn q(&mut self, msg: Q, _ctx: &Context<Self>) -> u64 {
            msg.0
        }
    }
}

mod t {
    use super::*;
    // `#[actor]` before 0.9 (the perf gate's baseline) needs these in scope.
    #[allow(unused_imports)]
    use spawned_concurrency::threads::{Actor, Context, Handler};
    pub struct Sink(pub u64);
    #[actor]
    impl Sink {
        #[request_handler]
        fn q(&mut self, msg: Q, _ctx: &Context<Self>) -> u64 {
            self.0 = self.0.wrapping_add(msg.0);
            self.0
        }
        #[send_handler]
        fn hit(&mut self, msg: Hit, _ctx: &Context<Self>) {
            self.0 = self.0.wrapping_add(msg.0);
        }
        #[request_handler]
        fn quit(&mut self, _msg: Quit, ctx: &Context<Self>) {
            ctx.stop();
        }
    }
}

/// (name, deterministic). The instruction-count gate runs only the
/// deterministic ones: everything on one thread (`async_ct_*`, a Tokio
/// current-thread runtime, identical counts run to run) or a lockstep
/// request/reply pair of threads (within 0.5%). Multi-threaded runtimes and
/// free-running OS-thread producers change how often actors park and wake
/// from run to run (up to ±20% instructions under callgrind), so those are
/// wall-clock only (`hotpath.py abba`).
const BENCHMARKS: &[(&str, bool)] = &[
    ("async_ct_burst", true),
    ("async_ct_request_seq", true),
    ("async_ct_request_conc16", true),
    ("async_ct_send_p1", true),
    ("async_ct_send_p2", true),
    // One actor's whole life per op: spawn, one request, a stop.
    ("async_ct_spawn", true),
    // Ethrex shapes. fanin: 8 connection-like producers send variable-size
    // frames to one actor, 256 each before yielding, so its queue runs deep
    // (op = one frame). lease: 16 callers take and return slots from a
    // peer-table actor with 8 slots, retrying when none is free (op = one
    // successful lease). reads: one reader's requests interleaved with 16
    // writes each from a writer, the read waiting behind them (op = one
    // read).
    ("async_ct_ethrex_fanin", true),
    ("async_ct_ethrex_lease", true),
    ("async_ct_ethrex_reads", true),
    ("async_ethrex_fanin", false),
    ("threads_spawn", false),
    ("threads_request_seq", true),
    ("threads_burst4", false),
    ("threads_send_p1", false),
    ("async_burst", false),
    ("async_request_seq", false),
    ("async_request_conc16", false),
    ("async_rpc_thread", false),
    ("async_send_p1", false),
    ("async_send_p2", false),
    ("threads_send_p2", false),
];

const WARMUP: u64 = 200;

fn runtime(current_thread: bool) -> tokio::runtime::Runtime {
    let mut builder = if current_thread {
        tokio::runtime::Builder::new_current_thread()
    } else {
        let mut b = tokio::runtime::Builder::new_multi_thread();
        b.worker_threads(2);
        b
    };
    builder.enable_all().build().unwrap()
}

/// Start an actor without waiting for `started()`: `spawn()` since the 0.9
/// unified start, `start()` before it (`hotpath.py` sets the cfg for an older
/// base), so both sides run the same workload.
#[cfg(not(hotpath_legacy_start))]
macro_rules! spawn_actor {
    ($actor:expr) => {
        $actor.spawn()
    };
}
#[cfg(hotpath_legacy_start)]
macro_rules! spawn_actor {
    ($actor:expr) => {
        $actor.start()
    };
}

/// Async actor benchmarks. Each returns the measured time; setup and warm-up
/// are outside it (the gate cancels them by differencing two sizes).
fn run_async(name: &str, n: u64) -> Duration {
    use spawned_concurrency::tasks::ActorStart;
    let current_thread = name.starts_with("async_ct_");
    let rt = runtime(current_thread);
    let name = name.replacen("async_ct_", "async_", 1);
    let name = name.as_str();
    if name == "async_spawn" {
        return rt.block_on(async {
            let life = |i: u64| async move {
                let actor = spawn_actor!(a::Sink(i));
                std::hint::black_box(actor.request(Q(i)).await.unwrap());
                actor.request(Quit).await.unwrap();
                // Let it reach its death point and publish.
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
            };
            for i in 0..WARMUP {
                life(i).await;
            }
            let start = Instant::now();
            for i in 0..n {
                life(i).await;
            }
            start.elapsed()
        });
    }
    if let Some(shape) = name.strip_prefix("async_ethrex_") {
        return run_ethrex(&rt, shape, n);
    }
    let actor = rt.block_on(async { spawn_actor!(a::Sink(0)) });
    let fence = |actor: &spawned_concurrency::tasks::ActorRef<a::Sink>| {
        rt.block_on(actor.request(Q(0))).unwrap();
    };
    for i in 0..WARMUP {
        rt.block_on(actor.request(Q(i))).unwrap();
    }
    let start = Instant::now();
    match name {
        // Every request is enqueued before the first reply is awaited.
        "async_burst" => rt.block_on(async {
            let all = (0..n).map(|i| actor.request(Q(i)));
            for r in futures::future::join_all(all).await {
                std::hint::black_box(r.unwrap());
            }
        }),
        "async_request_seq" | "async_request_conc16" => {
            let tasks = if name == "async_request_seq" { 1 } else { 16 };
            rt.block_on(async {
                let joins: Vec<_> = (0..tasks)
                    .map(|_| {
                        let actor = actor.clone();
                        tokio::spawn(async move {
                            for i in 0..n / tasks {
                                std::hint::black_box(actor.request(Q(i)).await.unwrap());
                            }
                        })
                    })
                    .collect();
                for j in joins {
                    j.await.unwrap();
                }
            })
        }
        // A foreign OS thread blocking on each reply.
        "async_rpc_thread" => {
            let h = rt.handle().clone();
            let actor = actor.clone();
            std::thread::spawn(move || {
                for i in 0..n {
                    std::hint::black_box(h.block_on(actor.request(Q(i))).unwrap());
                }
            })
            .join()
            .unwrap();
        }
        "async_send_p1" | "async_send_p2" => {
            let producers = if name == "async_send_p1" { 1 } else { 2 };
            if current_thread {
                // Two producer tasks on the one runtime thread, interleaved
                // in chunks; the actor runs when they yield.
                rt.block_on(async {
                    let joins: Vec<_> = (0..producers)
                        .map(|_| {
                            let actor = actor.clone();
                            tokio::spawn(async move {
                                for i in 0..n / producers {
                                    actor.send(Hit(i)).unwrap();
                                    if i % 64 == 63 {
                                        tokio::task::yield_now().await;
                                    }
                                }
                            })
                        })
                        .collect();
                    for j in joins {
                        j.await.unwrap();
                    }
                });
                fence(&actor);
                return start.elapsed();
            }
            std::thread::scope(|s| {
                for _ in 0..producers {
                    let actor = actor.clone();
                    s.spawn(move || {
                        for i in 0..n / producers {
                            actor.send(Hit(i)).unwrap();
                        }
                    });
                }
            });
            // FIFO per sender: this reply follows every message sent above.
            fence(&actor);
        }
        _ => panic!("unknown benchmark {name}"),
    }
    start.elapsed()
}

/// The Ethrex-shaped async benchmarks (see `BENCHMARKS`).
fn run_ethrex(rt: &tokio::runtime::Runtime, shape: &str, n: u64) -> Duration {
    use spawned_concurrency::tasks::ActorStart;
    match shape {
        "fanin" => {
            const PRODUCERS: u64 = 8;
            let actor = rt.block_on(async { spawn_actor!(a::Conn(0)) });
            let run = |count: u64| {
                rt.block_on(async {
                    let joins: Vec<_> = (0..PRODUCERS)
                        .map(|p| {
                            let actor = actor.clone();
                            tokio::spawn(async move {
                                for i in 0..count / PRODUCERS {
                                    let size = FRAME_SIZES[((i + p) % 8) as usize];
                                    actor.send(Frame(vec![i as u8; size])).unwrap();
                                    if i % 256 == 255 {
                                        tokio::task::yield_now().await;
                                    }
                                }
                            })
                        })
                        .collect();
                    for j in joins {
                        j.await.unwrap();
                    }
                    // FIFO per sender: every frame above is handled first.
                    std::hint::black_box(actor.request(Q(0)).await.unwrap());
                })
            };
            run(WARMUP * PRODUCERS);
            let start = Instant::now();
            run(n);
            start.elapsed()
        }
        "lease" => {
            let table = rt.block_on(async {
                spawn_actor!(a::PeerTable {
                    free: vec![SLOTS_PER_PEER; PEERS],
                    next: 0,
                })
            });
            let run = |count: u64| {
                rt.block_on(async {
                    let joins: Vec<_> = (0..LEASE_CALLERS)
                        .map(|_| {
                            let table = table.clone();
                            tokio::spawn(async move {
                                let mut leased = 0;
                                while leased < count / LEASE_CALLERS {
                                    match table.request(Acquire).await.unwrap() {
                                        Some(peer) => {
                                            // The request to the peer.
                                            tokio::task::yield_now().await;
                                            table.send(Release(peer)).unwrap();
                                            leased += 1;
                                        }
                                        None => tokio::task::yield_now().await,
                                    }
                                }
                            })
                        })
                        .collect();
                    for j in joins {
                        j.await.unwrap();
                    }
                    std::hint::black_box(table.request(Q(0)).await.unwrap());
                })
            };
            run(WARMUP * LEASE_CALLERS);
            let start = Instant::now();
            run(n);
            start.elapsed()
        }
        "reads" => {
            const WRITES_PER_READ: u64 = 16;
            let actor = rt.block_on(async { spawn_actor!(a::Sink(0)) });
            let run = |count: u64| {
                rt.block_on(async {
                    let writer = {
                        let actor = actor.clone();
                        tokio::spawn(async move {
                            for i in 0..count {
                                for w in 0..WRITES_PER_READ {
                                    actor.send(Hit(i + w)).unwrap();
                                }
                                tokio::task::yield_now().await;
                            }
                        })
                    };
                    for i in 0..count {
                        std::hint::black_box(actor.request(Q(i)).await.unwrap());
                    }
                    writer.await.unwrap();
                    std::hint::black_box(actor.request(Q(0)).await.unwrap());
                })
            };
            run(WARMUP);
            let start = Instant::now();
            run(n);
            start.elapsed()
        }
        _ => panic!("unknown benchmark async_ethrex_{shape}"),
    }
}

fn run_threads(name: &str, n: u64) -> Duration {
    use spawned_concurrency::threads::ActorStart;
    if name == "threads_spawn" {
        let start = Instant::now();
        for i in 0..n {
            let actor = spawn_actor!(t::Sink(i));
            std::hint::black_box(actor.request(Q(i)).unwrap());
            actor.request(Quit).unwrap();
        }
        return start.elapsed();
    }
    let actor = spawn_actor!(t::Sink(0));
    for i in 0..WARMUP {
        actor.request(Q(i)).unwrap();
    }
    let start = Instant::now();
    let (workers, send) = match name {
        "threads_burst4" => (4, false),
        "threads_request_seq" => (1, false),
        "threads_send_p1" => (1, true),
        "threads_send_p2" => (2, true),
        _ => panic!("unknown benchmark {name}"),
    };
    std::thread::scope(|s| {
        for _ in 0..workers {
            let actor = actor.clone();
            s.spawn(move || {
                for i in 0..n / workers {
                    if send {
                        actor.send(Hit(i)).unwrap();
                    } else {
                        std::hint::black_box(actor.request(Q(i)).unwrap());
                    }
                }
            });
        }
    });
    if send {
        actor.request(Q(0)).unwrap();
    }
    start.elapsed()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    // `list`: every benchmark; `list-gate`: the deterministic ones.
    if let Some(list @ ("list" | "list-gate")) = args.get(1).map(String::as_str) {
        for (b, deterministic) in BENCHMARKS {
            if list == "list" || *deterministic {
                println!("{b}");
            }
        }
        return;
    }
    let name = args[1].as_str();
    let n: u64 = args[2].parse().unwrap();
    assert!(BENCHMARKS.iter().any(|(b, _)| *b == name), "unknown benchmark {name}");
    let elapsed = if name.starts_with("async_") {
        run_async(name, n)
    } else {
        run_threads(name, n)
    };
    println!("{name},{n},{:.6}", elapsed.as_secs_f64());
    // Skip actor teardown: it is not part of any measurement.
    std::process::exit(0);
}
