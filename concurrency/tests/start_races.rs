//! Start races that need real threads: the windows inside one poll of the
//! child's task (its death point D, the destruction of its state, the
//! release of its name and slot, its publication) and inside one registry
//! commit, which the simulator never splits (`start_sim.rs` has the races
//! it can interleave, under PCT and DFS). Each pins its interleaving by an
//! explicit wait (a slow or hung destructor, a barrier) or a failpoint.
#![cfg(feature = "async")]
#![cfg_attr(spawned_sim, allow(unused_imports, dead_code))]

use spawned_concurrency::{
    message::Message,
    system::ActorSystem,
    tasks::{Actor, ActorStart, Backend, Context, Handler, StartOptions},
    Exit, ExitReason, PendingReply, StartError,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(10);

struct Ping;
impl Message for Ping {
    type Result = ();
}

/// A child whose state drop is slow and observable.
struct SlowDrop {
    dropped: Arc<AtomicBool>,
}
impl Actor for SlowDrop {
    async fn started(&mut self, _: &Context<Self>) -> Result<(), String> {
        Err("no config".into())
    }
}
impl Drop for SlowDrop {
    fn drop(&mut self) {
        std::thread::sleep(Duration::from_millis(50));
        self.dropped.store(true, Ordering::SeqCst);
    }
}

/// Planted bug 28: a failed start is answered only after the child's
/// publication: its state is already dropped (design 5.5,
/// `FailureAfterPublication`). Real threads: the waiter runs on another
/// worker while the child's slow destructor runs (on one thread the drop
/// always finishes before the waiter is polled).
#[cfg(not(spawned_sim))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_start_answers_after_the_state_drop() {
    let dropped = Arc::new(AtomicBool::new(false));
    let result = SlowDrop {
        dropped: dropped.clone(),
    }
    .start()
    .await;
    assert!(
        matches!(result, Err(StartError::InitFailed { pending: None, .. })),
        "{result:?}"
    );
    assert!(
        dropped.load(Ordering::SeqCst),
        "answered before the state drop"
    );
}

/// A child whose `started()` takes exactly `after`.
struct TakesExactly(Duration);
impl Actor for TakesExactly {
    async fn started(&mut self, _: &Context<Self>) {
        spawned_rt::tasks::sleep(self.0).await;
    }
}
impl Handler<Ping> for TakesExactly {
    async fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        reply.reply(());
    }
}

/// Planted bug 51 (S9, `NameUnique`): eight threads released together
/// start one name; exactly one commits. The name's check and insert are one
/// step under the registry's write lock: checked under the read lock and
/// inserted under a separate write lock, several starts see it free.
#[cfg(not(spawned_sim))] // real threads
#[test]
fn concurrent_named_starts_admit_one_holder() {
    const THREADS: usize = 8;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    for round in 0..200 {
        let name = format!("start-races-one-holder-{round}");
        let barrier = std::sync::Barrier::new(THREADS);
        let results: Vec<_> = std::thread::scope(|scope| {
            let starts: Vec<_> = (0..THREADS)
                .map(|_| {
                    scope.spawn(|| {
                        let _entered = rt.enter();
                        barrier.wait();
                        TakesExactly(Duration::ZERO)
                            .with_options(StartOptions::new().name(name.clone()))
                            .spawn()
                    })
                })
                .collect();
            starts.into_iter().map(|s| s.join().unwrap()).collect()
        });
        let mut holders = Vec::new();
        for result in results {
            match result {
                Ok(actor) => holders.push(actor),
                Err(StartError::AlreadyStarted { .. }) => {}
                Err(other) => panic!("{other:?}"),
            }
        }
        let committed = holders.len();
        rt.block_on(async {
            for actor in holders {
                actor.child_handle().stop();
                tokio::time::timeout(LIMIT, actor.wait_exit())
                    .await
                    .unwrap();
            }
        });
        assert_eq!(
            committed, 1,
            "round {round}: {committed} starts committed one name"
        );
    }
}

/// Planted bug 52 (S9/L8, `NoOverlapOnReuse`): a failed named start whose
/// state takes 50 ms to drop; a contender on another OS thread retries the
/// name from the moment the holder exists. The name is released after the
/// destruction, so the contender wins only once the old state is gone.
#[cfg(not(spawned_sim))] // real threads
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn name_reuse_waits_for_the_old_state_drop() {
    const NAME: &str = "start-races-reuse-after-drop";
    let dropped = Arc::new(AtomicBool::new(false));
    let runtime = tokio::runtime::Handle::current();
    let holder = SlowDrop {
        dropped: dropped.clone(),
    }
    .with_options(StartOptions::new().name(NAME))
    .spawn()
    .unwrap();
    let contender = std::thread::spawn({
        let dropped = dropped.clone();
        move || {
            let _entered = runtime.enter();
            let deadline = std::time::Instant::now() + LIMIT;
            loop {
                match TakesExactly(Duration::ZERO)
                    .with_options(StartOptions::new().name(NAME))
                    .spawn()
                {
                    Ok(actor) => return (dropped.load(Ordering::SeqCst), actor),
                    Err(StartError::AlreadyStarted { .. }) => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "the name never came free"
                        );
                        std::hint::spin_loop();
                    }
                    Err(other) => panic!("{other:?}"),
                }
            }
        }
    });
    let (was_dropped, actor) = tokio::task::spawn_blocking(move || contender.join().unwrap())
        .await
        .unwrap();
    assert!(
        was_dropped,
        "the name was reused while the old holder's state was still being dropped"
    );
    assert_eq!(holder.wait_exit().await, ExitReason::Normal);
    actor.child_handle().stop();
    actor.wait_exit().await;
}

/// A parent whose destructor hangs until released.
struct HangsInDrop {
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}
impl Actor for HangsInDrop {}
impl Drop for HangsInDrop {
    fn drop(&mut self) {
        let entered = self
            .entered
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(entered) = entered {
            let _ = entered.send(());
        }
        let release = self
            .release
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(release) = release {
            let _ = release.recv();
        }
    }
}

/// A trapping child that logs the exits it gets.
struct Trapper(Arc<Mutex<Vec<ExitReason>>>);
impl Actor for Trapper {
    async fn started(&mut self, ctx: &Context<Self>) {
        ctx.trap_exit(true);
    }
    async fn exit_received(&mut self, exit: Exit, _: &Context<Self>) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(exit.reason);
    }
}
impl Handler<Ping> for Trapper {
    async fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        reply.reply(());
    }
}

/// Planted bug 54 (design 5.2, `ParentSlotHeld`): a parent past its death
/// point whose state's destructor hangs is not yet published. Its linked
/// child gets no notice and its thread group's only slot stays taken until
/// the destructor returns.
#[cfg(not(spawned_sim))] // a destructor blocking its own thread
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parent_hung_in_drop_keeps_children_unnotified_and_slot_held() {
    let system = ActorSystem::new().unwrap();
    let group = system.thread_group("start-races-hung-drop", 1).unwrap();
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let parent = HangsInDrop {
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
    }
    .with_options(&group)
    .start()
    .await
    .unwrap();
    let exits = Arc::new(Mutex::new(Vec::new()));
    let child = Trapper(exits.clone())
        .with_options(StartOptions::new().backend(Backend::Async))
        .start_link(&parent.context())
        .await
        .unwrap();
    parent.child_handle().stop();
    tokio::task::spawn_blocking(move || entered.recv_timeout(LIMIT).unwrap())
        .await
        .unwrap();
    // Past D, in destruction: no notice yet, and the slot is still taken.
    assert!(!parent.child_handle().is_alive());
    child.request(Ping).await.unwrap();
    assert!(
        exits.lock().unwrap_or_else(|p| p.into_inner()).is_empty(),
        "the parent's notice was delivered before its publication"
    );
    assert!(parent.child_handle().exit_reason().is_none());
    assert!(matches!(
        TakesExactly(Duration::ZERO)
            .with_options(&group)
            .start()
            .await,
        Err(StartError::Capacity)
    ));
    release.send(()).unwrap();
    assert_eq!(parent.wait_exit().await, ExitReason::Normal);
    // Published: the owned child is shut down (S8) and, trapping, gets
    // the parent's notice first or not at all, never before publication.
    tokio::time::timeout(LIMIT, child.wait_exit())
        .await
        .unwrap();
    let exits = exits.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert!(exits.iter().all(|r| *r == ExitReason::Normal), "{exits:?}");
    assert!(system.shutdown(LIMIT).await.complete);
}

/// Planted bug 25 (failpoint), revised for the absolute deadline (Codex
/// review of 0.9, item 7): the timer task is delayed past the moment
/// `started()` returns (`start.init_timer_fire`), as a blocked runtime
/// would delay it. The expiry is an instant, not the task's arrival: the
/// decision after it is the timer's (`InitTimeout`), and the late task then
/// finds the cell committed and does nothing.
#[cfg(all(feature = "failpoints", not(spawned_sim)))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delayed_timer_task_does_not_extend_the_deadline() {
    use spawned_concurrency::failpoints::{self, Action, FailPoint, FailScenario};
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "start.init_timer_fire",
        FailPoint::new(Action::Delay(Duration::from_millis(400))).times(1),
    )
    .unwrap();
    let started = TakesExactly(Duration::from_millis(100))
        .with_options(StartOptions::new().init_timeout(Duration::from_millis(20)))
        .start()
        .await;
    assert!(
        matches!(started, Err(StartError::InitTimeout { .. })),
        "a start that returned after its deadline became ready: {:?}",
        started.map(|a| a.id())
    );
    assert_eq!(
        failpoints::stats("start.init_timer_fire").fired,
        1,
        "the timer task was not delayed"
    );
}

/// Codex review of #335, blocker 2: an `init_timeout` whose expiry is not
/// representable is no timeout; the start must not panic after its commit.
#[spawned_macros::sim_test]
async fn a_huge_init_timeout_is_no_timeout() {
    let actor = TakesExactly(Duration::ZERO)
        .with_options(StartOptions::new().init_timeout(Duration::MAX))
        .start()
        .await
        .expect("started");
    actor.request(Ping).await.unwrap();
    actor.child_handle().stop();
    actor.join().await;
}
