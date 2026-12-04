//! Start races that need real threads: the windows inside one poll of the
//! child's task (its death point D, the destruction of its state, the
//! release of its name and slot, its publication) and inside one registry
//! commit, which the simulator never splits (`start_sim.rs` has the races
//! it can interleave, under PCT and DFS). Each pins its interleaving by an
//! explicit wait (a gated or hung destructor, a barrier, a gated
//! subscriber call). No failpoints: their sites are process-global
//! (`failpoints.rs`).
#![cfg(feature = "async")]
#![cfg_attr(spawned_sim, allow(unused_imports, dead_code))]

use spawned_concurrency::{
    message::Message,
    system::ActorSystem,
    tasks::{Actor, ActorRef, ActorStart, Context, Handler, Name, StartOptions, Starting},
    ChildHandle, Exit, ExitReason, PendingReply, StartError,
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

/// A failed start whose state's destructor blocks until released.
struct GatedDrop {
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}
impl GatedDrop {
    fn new() -> (
        Self,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let state = Self {
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        };
        (state, entered, release)
    }
}
impl Actor for GatedDrop {
    async fn started(&mut self, _: &Context<Self>) -> Result<(), String> {
        Err("no config".into())
    }
}
impl Drop for GatedDrop {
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
            let _ = release.recv_timeout(LIMIT);
        }
    }
}

fn multi_thread() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// Planted bug 52 (S9/L8, `NoOverlapOnReuse`): a failed named start's state
/// is being dropped (past its death point, its destructor held by a gate).
/// While the gate holds, a new start of the name is refused with the old
/// holder; once the destructor returns and the holder is published, the
/// name is free at once. Releasing the name at D lets the new start in
/// beside the old state.
#[cfg(not(spawned_sim))] // a destructor blocking its own thread
#[test]
fn name_reuse_waits_for_the_old_state_drop() {
    const NAME: &str = "start-races-reuse-after-drop";
    let rt = multi_thread();
    let (state, entered, release) = GatedDrop::new();
    let _entered_rt = rt.enter();
    let holder = state
        .with_options(StartOptions::new().name(NAME))
        .spawn()
        .unwrap();
    entered.recv_timeout(LIMIT).unwrap();
    // Past D, the old state still being dropped.
    assert!(!holder.child_handle().is_alive());
    match TakesExactly(Duration::ZERO)
        .with_options(StartOptions::new().name(NAME))
        .spawn()
    {
        Err(StartError::AlreadyStarted { existing, .. }) => assert_eq!(
            existing.map(|e| e.id()),
            Some(holder.id()),
            "refused by another holder"
        ),
        other => panic!(
            "a new start of the name while the old state is dropped: {:?}",
            other.map(|a| a.id())
        ),
    }
    release.send(()).unwrap();
    assert_eq!(rt.block_on(holder.wait_exit()), ExitReason::Normal);
    let reused = TakesExactly(Duration::ZERO)
        .with_options(StartOptions::new().name(NAME))
        .spawn()
        .expect("the name is free once the holder is published");
    reused.child_handle().stop();
    rt.block_on(reused.wait_exit());
}

/// Planted bug 52, its second check (S9, `NameHeldUntilReleased`): while a
/// failed named start's state is being dropped, the name still resolves to
/// that holder; after its publication, to nothing.
#[cfg(not(spawned_sim))] // a destructor blocking its own thread
#[test]
fn name_lookup_finds_the_holder_while_its_state_drops() {
    const NAME: &str = "start-races-lookup-during-drop";
    let name: Name<GatedDrop> = Name::from_string(NAME.to_owned());
    let rt = multi_thread();
    let (state, entered, release) = GatedDrop::new();
    let _entered_rt = rt.enter();
    let holder = state
        .with_options(StartOptions::new().name(name.clone()))
        .spawn()
        .unwrap();
    entered.recv_timeout(LIMIT).unwrap();
    let found = name.whereis().map(|a| a.id());
    release.send(()).unwrap();
    assert_eq!(rt.block_on(holder.wait_exit()), ExitReason::Normal);
    assert_eq!(
        found,
        Some(holder.id()),
        "the name was released before the old state was dropped"
    );
    assert!(
        name.whereis().is_none(),
        "the name outlived its publication"
    );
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

/// A trapping actor, not owned by the parent it links to in `started()`,
/// that logs the exits it gets.
struct Observer {
    parent: ChildHandle,
    exits: Arc<Mutex<Vec<ExitReason>>>,
}
impl Actor for Observer {
    async fn started(&mut self, ctx: &Context<Self>) {
        ctx.trap_exit(true);
        ctx.link(&self.parent);
    }
    async fn exit_received(&mut self, exit: Exit, _: &Context<Self>) {
        self.exits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(exit.reason);
    }
}
impl Handler<Ping> for Observer {
    async fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        reply.reply(());
    }
}

/// Planted bug 54 (design 5.2, `ParentSlotHeld`): a parent past its death
/// point whose state's destructor hangs is not yet published. An unowned
/// trapping actor linked to it gets no notice, and the parent's thread
/// group's only slot stays taken, until the destructor returns; then the
/// observer gets exactly one `Exit` (`Normal`).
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
    let observer = Observer {
        parent: parent.child_handle(),
        exits: exits.clone(),
    }
    .start()
    .await
    .unwrap();
    assert!(observer.child_handle().links().contains(&parent.id()));
    parent.child_handle().stop();
    tokio::task::spawn_blocking(move || entered.recv_timeout(LIMIT).unwrap())
        .await
        .unwrap();
    // Past D, in destruction: no notice yet, and the slot is still taken.
    assert!(!parent.child_handle().is_alive());
    observer.request(Ping).await.unwrap();
    assert_eq!(
        *exits.lock().unwrap_or_else(|p| p.into_inner()),
        Vec::<ExitReason>::new(),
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
    tokio::time::timeout(LIMIT, async {
        while exits.lock().unwrap_or_else(|p| p.into_inner()).is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the parent's notice after its publication");
    // A second notice would be queued behind this request's.
    observer.request(Ping).await.unwrap();
    assert_eq!(
        *exits.lock().unwrap_or_else(|p| p.into_inner()),
        [ExitReason::Normal]
    );
    observer.child_handle().stop();
    observer.wait_exit().await;
    assert!(system.shutdown(LIMIT).await.complete);
}

/// Blocks the diagnostic logged between a non-ready startup decision that
/// superseded an init error and the death point (the only event with a
/// `row` field) until released.
struct GateBetweenDecisionAndDeath {
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}
impl tracing::Subscriber for GateBetweenDecisionAndDeath {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().fields().field("row").is_none() {
            return;
        }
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
            let _ = release.recv_timeout(LIMIT);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// A child that returns `Init::error` once released.
struct ErrsWhenReleased {
    entered: Option<tokio::sync::oneshot::Sender<()>>,
    gate: Option<tokio::sync::oneshot::Receiver<()>>,
}
impl Actor for ErrsWhenReleased {
    async fn started(&mut self, _: &Context<Self>) -> Result<(), String> {
        if let Some(entered) = self.entered.take() {
            let _ = entered.send(());
        }
        if let Some(gate) = self.gate.take() {
            let _ = gate.await;
        }
        Err("no config".into())
    }
}

/// Planted bug 53 (2.3, `ReportedReasonFinal`): a kill between a non-ready
/// startup decision and the death point changes nothing. The child holds
/// an untrapped `Shutdown` signal when `started()` returns an error: the
/// decision is row 3 with reason `Shutdown`. While the child's own thread
/// is held between that decision and its death point (in the subscriber
/// call for the diagnostic it logs there), another thread kills it. The
/// final reason, and the answer's, stay `Shutdown`; an unfrozen reason
/// becomes `Killed`.
#[cfg(not(spawned_sim))] // a kill from another OS thread
#[test]
fn a_kill_between_the_decision_and_death_keeps_the_decided_reason() {
    let (log_entered_tx, log_entered) = std::sync::mpsc::channel();
    let (log_release, log_release_rx) = std::sync::mpsc::channel();
    let gate = GateBetweenDecisionAndDeath {
        entered: Mutex::new(Some(log_entered_tx)),
        release: Mutex::new(Some(log_release_rx)),
    };
    let (handle_tx, handle_rx) = std::sync::mpsc::channel::<ChildHandle>();
    let killer = std::thread::spawn(move || {
        let child = handle_rx.recv_timeout(LIMIT).unwrap();
        log_entered.recv_timeout(LIMIT).unwrap();
        child.kill();
        log_release.send(()).unwrap();
    });
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (answer, reason) = tracing::subscriber::with_default(gate, || {
        rt.block_on(async {
            let (entered_tx, entered) = tokio::sync::oneshot::channel();
            let (release, gate) = tokio::sync::oneshot::channel();
            let starting = ErrsWhenReleased {
                entered: Some(entered_tx),
                gate: Some(gate),
            }
            .start();
            let child = starting.actor_ref().unwrap();
            handle_tx.send(child.child_handle()).unwrap();
            entered.await.unwrap();
            child.child_handle().exit(ExitReason::Shutdown(None));
            release.send(()).unwrap();
            let answer = starting.await.map(|a| a.id());
            (answer, child.wait_exit().await)
        })
    });
    killer.join().unwrap();
    assert_eq!(
        reason,
        ExitReason::Shutdown(None),
        "a kill after the decision applied"
    );
    assert!(
        matches!(
            answer,
            Err(StartError::InitExited {
                reason: ExitReason::Shutdown(None),
                pending: None
            })
        ),
        "{answer:?}"
    );
}

/// A non-trapping parent that holds a `start_link`'s wait between turns.
struct HoldsWait {
    waiting: Option<Starting<Naps, ActorRef<Naps>>>,
}
impl Actor for HoldsWait {}
struct Begin;
impl Message for Begin {
    type Result = ChildHandle;
}
struct Abandon;
impl Message for Abandon {
    type Result = ();
}
impl Handler<Begin> for HoldsWait {
    async fn handle(
        &mut self,
        _: Begin,
        reply: PendingReply<'_, ChildHandle>,
        ctx: &Context<Self>,
    ) {
        let starting = Naps(Duration::from_millis(50))
            .with_options(StartOptions::new().init_timeout(Duration::from_millis(10)))
            .start_link(ctx);
        let child = starting.actor_ref().unwrap().child_handle();
        self.waiting = Some(starting);
        reply.reply(child);
    }
}
impl Handler<Abandon> for HoldsWait {
    async fn handle(&mut self, _: Abandon, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        self.waiting = None;
        reply.reply(());
    }
}

/// A child whose `started()` naps.
struct Naps(Duration);
impl Actor for Naps {
    async fn started(&mut self, _: &Context<Self>) {
        spawned_rt::tasks::sleep(self.0).await;
    }
}

/// Planted bug 50 (X8, agy F1; `AbandonedNoticeDelivered`): a start_link
/// times out (its `started()` returns after the expiry) and is published
/// while its non-trapping parent still holds the wait, so the `Killed`
/// notice waits for the answer. The parent then drops the wait unanswered:
/// the notice is handed on and the parent ends `Killed`. Dropping a waiting
/// `TimedOut` notice at publication kills nobody.
#[spawned_macros::sim_test]
async fn abandoned_timed_out_start_link_kills_a_nontrapping_parent() {
    let p = HoldsWait { waiting: None }.start().await.unwrap();
    let child = p.request(Begin).await.unwrap();
    assert_eq!(
        spawned_rt::tasks::timeout(LIMIT, child.wait_exit_async())
            .await
            .unwrap(),
        ExitReason::Killed
    );
    assert!(
        p.child_handle().is_alive(),
        "the notice was not held for the wait"
    );
    p.request(Abandon).await.unwrap();
    assert_eq!(
        spawned_rt::tasks::timeout(LIMIT, p.wait_exit())
            .await
            .expect("the abandoned notice never reached the parent"),
        ExitReason::Killed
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
