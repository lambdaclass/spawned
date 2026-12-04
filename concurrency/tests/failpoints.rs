//! Drives each lifecycle failpoint site (`--features failpoints`) and checks
//! that framework invariants hold: supervisors restart per policy and budget,
//! shutdown completes or reports within its deadline, a generation is never
//! published after stop or twice, and registry entries do not outlive owners.
//!
//! Sites are process-global; every test holds a `FailScenario`, which
//! serializes the tests in this binary and prints the seed on failure.
#![cfg(all(feature = "failpoints", feature = "async"))]

#[macro_use]
#[path = "support/deadline.rs"]
mod deadline;
use spawned_concurrency::{
    failpoints::{self, Action, FailPoint, FailScenario},
    message::Message,
    registry,
    supervision::{
        Backoff, ChildSpec, ChildStartError, ChildState, SupervisorConfig, SupervisorError,
    },
    system::{ActorSystem, SystemError},
    tasks::{Actor, ActorRef, ActorStart, Context, Handler},
    ChildHandle, Down, ExitReason,
};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(4);

fn config(max_restarts: usize) -> SupervisorConfig {
    SupervisorConfig::default()
        .max_restarts(max_restarts)
        .backoff(
            Backoff::default()
                .initial(Duration::from_millis(1))
                .maximum(Duration::from_millis(4))
                .jitter(false)
                .seed(7),
        )
}

/// Wait until a site has been reached `n` times.
async fn reached(site: &str, n: u64) {
    let began = Instant::now();
    while failpoints::stats(site).hits < n {
        assert!(began.elapsed() < LIMIT, "site {site} not reached {n} times");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

struct Crash;
impl Message for Crash {
    type Result = ();
}
struct Ping;
impl Message for Ping {
    type Result = ();
}

/// Records each started generation; optionally registers a name.
#[derive(Clone, Default)]
struct Started(Arc<Mutex<Vec<ChildHandle>>>);
impl Started {
    fn handles(&self) -> Vec<ChildHandle> {
        self.0.lock().unwrap().clone()
    }
}
struct Worker {
    started: Started,
    /// Trap exits, so stopped() runs on a parent's shutdown (v0.8, E3).
    trap: bool,
    name: Option<&'static str>,
    registration: Arc<Mutex<Option<bool>>>,
}
impl Worker {
    fn new(started: &Started) -> Self {
        Self {
            started: started.clone(),
            trap: false,
            name: None,
            registration: Default::default(),
        }
    }
}
impl Actor for Worker {
    async fn started(&mut self, ctx: &Context<Self>) {
        if self.trap {
            ctx.trap_exit(true);
        }
        self.started
            .0
            .lock()
            .unwrap()
            .push(ctx.actor_ref().child_handle());
        if let Some(name) = self.name {
            *self.registration.lock().unwrap() = Some(ctx.register_name(name).is_ok());
        }
    }
}
impl Handler<Crash> for Worker {
    async fn handle(
        &mut self,
        _: Crash,
        _reply: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
        panic!("injected child failure");
    }
}
impl Handler<Ping> for Worker {
    async fn handle(
        &mut self,
        _: Ping,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
        reply.reply(());
    }
}

// ---------------------------------------------------------------- child.factory

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn factory_errors_restart_within_budget_and_count_generations() {
    let _scenario = FailScenario::setup();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-factory", 1).unwrap();
    let started = Started::default();
    let constructed = Arc::new(AtomicUsize::new(0));
    let mut tree = system.supervisor(config(10)).unwrap();
    let (s, c) = (started.clone(), constructed.clone());
    let child = tree
        .add(ChildSpec::new("worker", &group, move |_| {
            let (s, c) = (s.clone(), c.clone());
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok::<_, String>(Worker::new(&s))
            }
        }))
        .unwrap();
    let tree = within!(tree.start()).await.unwrap();
    // v0.8 (S1): a first start is never retried, so the failures are
    // injected into the replacements after a crash.
    failpoints::configure("child.factory", FailPoint::new(Action::Error).times(3)).unwrap();
    child.wait_ready().await.unwrap().send(Crash).unwrap();
    let current = child.wait_for_generation(1).await.unwrap();
    // Three injected failures, each its own generation, then one success.
    assert_eq!(failpoints::stats("child.factory").fired, 3);
    assert_eq!(child.snapshot().generation, 5);
    assert_eq!(constructed.load(Ordering::SeqCst), 2);
    assert_eq!(started.handles().len(), 2);
    assert_eq!(started.handles()[1].id(), current.id());
    assert!(tree.failure().is_none());
    let report = tree.shutdown(LIMIT).await;
    assert!(report.complete && report.failure.is_none());
    assert!(system.shutdown(LIMIT).await.complete);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persistent_factory_failure_fails_startup_without_retry() {
    let _scenario = FailScenario::setup();
    failpoints::configure("child.factory", Action::Error).unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-exhaust", 1).unwrap();
    let started = Started::default();
    let mut tree = system.supervisor(config(2)).unwrap();
    let s = started.clone();
    let child = tree
        .add(ChildSpec::new("worker", &group, move |_| {
            let s = s.clone();
            async move { Ok::<_, String>(Worker::new(&s)) }
        }))
        .unwrap();
    match within!(tree.start()).await {
        Err(SupervisorError::FailedToStartChild { child, cause, .. }) => {
            assert_eq!(child, "worker");
            assert!(
                matches!(&*cause, ChildStartError::Factory(e) if e.contains("failpoint child.factory")),
                "{cause}"
            )
        }
        other => panic!("expected a first-start failure, got {:?}", other.err()),
    }
    // v0.8 (S1): one attempt; a first start is not retried.
    assert_eq!(failpoints::stats("child.factory").fired, 1);
    assert!(started.handles().is_empty());
    assert!(child.current().is_err());
    assert!(system.shutdown(LIMIT).await.complete);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn factory_panic_is_a_failed_start_not_a_controller_failure() {
    let _scenario = FailScenario::setup();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-factory-panic", 1).unwrap();
    let started = Started::default();
    let mut tree = system.supervisor(config(5)).unwrap();
    let s = started.clone();
    let child = tree
        .add(ChildSpec::new("worker", &group, move |_| {
            let s = s.clone();
            async move { Ok::<_, String>(Worker::new(&s)) }
        }))
        .unwrap();
    let tree = within!(tree.start()).await.unwrap();
    // v0.8 (S1): injected into the replacement; a first start is not retried.
    failpoints::configure("child.factory", FailPoint::new(Action::Panic).times(1)).unwrap();
    child.wait_ready().await.unwrap().send(Crash).unwrap();
    child.wait_for_generation(1).await.unwrap();
    let snapshot = child.snapshot();
    assert_eq!(snapshot.generation, 3);
    assert!(snapshot
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("factory panicked") && e.contains("child.factory")));
    assert!(tree.failure().is_none());
    assert!(tree.shutdown(LIMIT).await.complete);
    assert!(system.shutdown(LIMIT).await.complete);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seeded_probabilistic_factory_failures_match_generation_count() {
    let _scenario = FailScenario::setup();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-probability", 1).unwrap();
    let started = Started::default();
    let mut tree = system.supervisor(config(1000)).unwrap();
    let s = started.clone();
    let child = tree
        .add(ChildSpec::new("worker", &group, move |_| {
            let s = s.clone();
            async move { Ok::<_, String>(Worker::new(&s)) }
        }))
        .unwrap();
    let tree = within!(tree.start()).await.unwrap();
    let mut actor = child.wait_ready().await.unwrap();
    // Armed after the initial start: since S1 any failed first start fails
    // `start()`, so only replacements may fail (and are retried).
    failpoints::configure(
        "child.factory",
        FailPoint::new(Action::Error).probability(0.5),
    )
    .unwrap();
    for _ in 0..8 {
        let generation = child.snapshot().generation;
        actor.send(Crash).unwrap();
        actor = within!(child.wait_for_generation(generation))
            .await
            .unwrap();
    }
    // Every generation is either an injected failure or a started actor.
    let fired = failpoints::stats("child.factory").fired as usize;
    assert_eq!(
        child.snapshot().generation as usize,
        fired + started.handles().len()
    );
    assert_eq!(started.handles().len(), 9);
    assert!(tree.failure().is_none());
    assert!(tree.shutdown(LIMIT).await.complete);
    assert!(system.shutdown(LIMIT).await.complete);
}

// ------------------------------------------------ child.after_ready_before_publish

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ready_generation_discarded_before_publication_is_never_current() {
    let _scenario = FailScenario::setup();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-discard", 1).unwrap();
    let started = Started::default();
    let mut tree = system.supervisor(config(5)).unwrap();
    let s = started.clone();
    let child = tree
        .add(ChildSpec::new("worker", &group, move |_| {
            let s = s.clone();
            async move { Ok::<_, String>(Worker::new(&s)) }
        }))
        .unwrap();
    let tree = within!(tree.start()).await.unwrap();
    // v0.8 (S1): a discarded first start fails start(), so discard a
    // replacement.
    failpoints::configure(
        "child.after_ready_before_publish",
        FailPoint::new(Action::Error).times(1),
    )
    .unwrap();
    child.wait_ready().await.unwrap().send(Crash).unwrap();
    let current = child.wait_for_generation(1).await.unwrap();
    let handles = started.handles();
    assert_eq!(handles.len(), 3);
    assert_ne!(handles[1].id(), current.id());
    assert_eq!(handles[2].id(), current.id());
    // The discarded generation was stopped, not leaked.
    let reason = tokio::time::timeout(LIMIT, handles[1].wait_exit_async())
        .await
        .unwrap();
    assert_eq!(reason, ExitReason::Shutdown(None));
    assert_eq!(child.snapshot().generation, 3);
    assert!(tree.shutdown(LIMIT).await.complete);
    assert!(system.shutdown(LIMIT).await.complete);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_publication_window_never_publishes() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "child.after_ready_before_publish",
        FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-publish-race", 1).unwrap();
    let started = Started::default();
    let mut tree = system.supervisor(config(5)).unwrap();
    let s = started.clone();
    let child = tree
        .add(ChildSpec::new("worker", &group, move |_| {
            let s = s.clone();
            async move { Ok::<_, String>(Worker::new(&s)) }
        }))
        .unwrap();
    let startup = tokio::spawn(tree.start());
    reached("child.after_ready_before_publish", 1).await;
    let report = system.shutdown(LIMIT).await;
    assert!(report.complete, "{:?}", report.unfinished_actors);
    assert!(matches!(
        startup.await.unwrap(),
        Err(SupervisorError::Stopped)
    ));
    let snapshot = child.snapshot();
    assert_eq!(snapshot.generation, 1);
    assert_eq!(snapshot.state, ChildState::Stopped);
    assert!(child.current().is_err());
    assert_eq!(started.handles().len(), 1);
    assert!(started.handles()[0].exit_reason().is_some());
}

// ------------------------------------- supervisor.before_restart / during_backoff

async fn stop_while_restart_is_pending(site: &str) {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        site,
        FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-restart-race", 1).unwrap();
    let started = Started::default();
    let constructed = Arc::new(AtomicUsize::new(0));
    let mut tree = system.supervisor(config(5)).unwrap();
    let (s, c) = (started.clone(), constructed.clone());
    let child = tree
        .add(ChildSpec::new("worker", &group, move |_| {
            let (s, c) = (s.clone(), c.clone());
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok::<_, String>(Worker::new(&s))
            }
        }))
        .unwrap();
    let tree = within!(tree.start()).await.unwrap();
    child.wait_ready().await.unwrap().send(Crash).unwrap();
    reached(site, 1).await;
    let report = tree.shutdown(LIMIT).await;
    assert!(report.complete);
    assert!(report.failure.is_none(), "{:?}", report.failure);
    // The stop won: no generation was started after it.
    assert_eq!(constructed.load(Ordering::SeqCst), 1);
    assert_eq!(child.snapshot().generation, 1);
    assert_eq!(child.snapshot().state, ChildState::Stopped);
    assert!(system.shutdown(LIMIT).await.complete);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_before_restart_prevents_new_generation() {
    stop_while_restart_is_pending("supervisor.before_restart").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_after_backoff_before_retry_prevents_new_generation() {
    stop_while_restart_is_pending("supervisor.during_backoff").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn controller_panic_before_restart_fails_supervisor_and_shuts_down() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "supervisor.before_restart",
        FailPoint::new(Action::Panic).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-controller-panic", 1).unwrap();
    let started = Started::default();
    let mut tree = system.supervisor(config(5)).unwrap();
    let s = started.clone();
    let child = tree
        .add(ChildSpec::new("worker", &group, move |_| {
            let s = s.clone();
            async move { Ok::<_, String>(Worker::new(&s)) }
        }))
        .unwrap();
    let tree = within!(tree.start()).await.unwrap();
    child.wait_ready().await.unwrap().send(Crash).unwrap();
    tokio::time::timeout(LIMIT, tree.join()).await.unwrap();
    assert!(tree
        .failure()
        .is_some_and(|f| f.contains("child controller panicked")));
    assert_eq!(child.snapshot().state, ChildState::Failed);
    assert!(system.shutdown(LIMIT).await.complete);
}

// -------------------------------------------------------- child.before_cleanup_join

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_controller_after_completed_cleanup_is_not_a_cleanup_failure() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "child.before_cleanup_join",
        FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-cleanup", 1).unwrap();
    let started = Started::default();
    let mut tree = system.supervisor(config(5)).unwrap();
    let s = started.clone();
    let child = tree
        .add(
            ChildSpec::new("worker", &group, move |_| {
                let s = s.clone();
                async move { Ok::<_, String>(Worker::new(&s)) }
            })
            .shutdown_timeout(Duration::from_millis(100)),
        )
        .unwrap();
    let tree = within!(tree.start()).await.unwrap();
    child.wait_ready().await.unwrap().send(Crash).unwrap();
    within!(child.wait_for_generation(1)).await.unwrap();
    assert_eq!(failpoints::stats("child.before_cleanup_join").fired, 1);
    assert!(tree.failure().is_none(), "{:?}", tree.failure());
    assert!(tree.shutdown(LIMIT).await.complete);
    assert!(system.shutdown(LIMIT).await.complete);
}

/// S2: once a cleanup is stuck the child's snapshot settles as `Failed`,
/// and stays so when the stuck actor finally exits: the controller's
/// post-exit bookkeeping (held here at `child.before_cleanup_join`) must
/// not move it back to `Stopping`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stuck_cleanup_stays_failed_after_the_late_exit() {
    struct SlowStopped(Option<tokio::sync::oneshot::Receiver<()>>);
    impl Actor for SlowStopped {
        async fn stopped(&mut self, _: &Context<Self>) {
            if let Some(release) = self.0.take() {
                let _ = release.await;
            }
        }
    }
    let _scenario = FailScenario::setup();
    let site = "child.before_cleanup_join";
    failpoints::configure(
        site,
        FailPoint::new(Action::Delay(Duration::from_millis(500))).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-stuck-settled", 1).unwrap();
    let mut tree = system.supervisor(config(5)).unwrap();
    let (release, held) = tokio::sync::oneshot::channel();
    let held = Arc::new(Mutex::new(Some(held)));
    let child = tree
        .add(
            ChildSpec::new("slow", &group, move |_| {
                let held = held.lock().unwrap().take();
                async move { Ok::<_, String>(SlowStopped(held)) }
            })
            .shutdown_timeout(Duration::from_millis(20)),
        )
        .unwrap();
    let tree = within!(tree.start()).await.unwrap();
    // Its own stop, through a stopped() that outlives shutdown_timeout.
    child.current().unwrap().child_handle().stop();
    within!(async {
        while child.snapshot().state != ChildState::Failed {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    assert_eq!(failpoints::stats(site).hits, 0);
    release.send(()).unwrap();
    // The late exit is processed; the controller is now held at the site.
    within!(reached(site, 1)).await;
    assert_eq!(child.snapshot().state, ChildState::Failed);
    within!(tree.join()).await;
    assert_eq!(child.snapshot().state, ChildState::Failed);
    assert!(tree.failure().unwrap().contains("actor cleanup stuck"));
    assert!(system.shutdown(LIMIT).await.complete);
}

// -------------------------------------------------------- shutdown.before_stop_child

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_stop_turn_reports_incomplete_at_deadline_then_joins() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "shutdown.before_stop_child",
        FailPoint::new(Action::Delay(Duration::from_millis(2000))).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-stop-turn", 1).unwrap();
    let started = Started::default();
    let mut tree = system.supervisor(config(5)).unwrap();
    let s = started.clone();
    let child = tree
        .add(ChildSpec::new("worker", &group, move |_| {
            let s = s.clone();
            async move { Ok::<_, String>(Worker::new(&s)) }
        }))
        .unwrap();
    let tree = within!(tree.start()).await.unwrap();
    child.wait_ready().await.unwrap();
    let began = Instant::now();
    let report = tree.shutdown(Duration::from_millis(100)).await;
    assert!(!report.complete);
    // Returns at its deadline, well before the delayed stop turn finishes.
    assert!(began.elapsed() < Duration::from_millis(1500));
    tokio::time::timeout(LIMIT, tree.join()).await.unwrap();
    assert!(tree.failure().is_none(), "{:?}", tree.failure());
    assert_eq!(child.snapshot().state, ChildState::Stopped);
    assert!(system.shutdown(LIMIT).await.complete);
}

// ---------------------------------------------------- system.shutdown_before_target

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_system_coordinator_reports_then_completes() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "system.shutdown_before_target",
        FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-system", 2).unwrap();
    let started = Started::default();
    let a = Worker::new(&started).with_options(&group).spawn().unwrap();
    let b = Worker::new(&started).with_options(&group).spawn().unwrap();
    within!(a.ready()).await.unwrap();
    within!(b.ready()).await.unwrap();
    let report = system.shutdown(Duration::from_millis(50)).await;
    assert!(!report.complete);
    let report = report.wait(LIMIT).await;
    assert!(report.complete);
    assert!(a.exit_reason().is_some() && b.exit_reason().is_some());
}

// ------------------------------------------------- system.group_start / reserve

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_group_start_rolls_back_and_frees_the_name() {
    let _scenario = FailScenario::setup();
    failpoints::configure("system.group_start", FailPoint::new(Action::Error).times(2)).unwrap();
    let system = ActorSystem::new().unwrap();
    assert!(matches!(
        system.async_group("fp-group", 2),
        Err(SystemError::Runtime(_))
    ));
    assert!(matches!(
        system.thread_group("fp-threads", 2),
        Err(SystemError::Runtime(_))
    ));
    let group = system.async_group("fp-group", 2).unwrap();
    let threads = system.thread_group("fp-threads", 2).unwrap();
    let started = Started::default();
    Worker::new(&started)
        .with_options(&group)
        .spawn()
        .unwrap()
        .ready()
        .await
        .unwrap();
    Worker::new(&started)
        .with_options(&threads)
        .spawn()
        .unwrap()
        .ready()
        .await
        .unwrap();
    assert!(system.shutdown(LIMIT).await.complete);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn placement_failure_is_reported_and_fails_the_supervisor() {
    let _scenario = FailScenario::setup();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-reserve", 1).unwrap();
    let started = Started::default();
    failpoints::configure("system.reserve", FailPoint::new(Action::Error).times(1)).unwrap();
    assert!(matches!(
        Worker::new(&started).with_options(&group).spawn(),
        Err(spawned_concurrency::StartError::Capacity)
    ));
    failpoints::configure("system.reserve", Action::Error).unwrap();
    let mut tree = system.supervisor(config(5)).unwrap();
    let s = started.clone();
    let child = tree
        .add(ChildSpec::new("worker", &group, move |_| {
            let s = s.clone();
            async move { Ok::<_, String>(Worker::new(&s)) }
        }))
        .unwrap();
    match within!(tree.start()).await {
        Err(SupervisorError::FailedToStartChild { child, cause, .. }) => {
            assert_eq!(child, "worker");
            assert!(matches!(*cause, ChildStartError::Start(_)), "{cause}")
        }
        other => panic!("expected placement failure, got {:?}", other.err()),
    }
    // v0.8 (S2): start() returns after the rollback, so the never-started
    // child is already terminal (#223 polled for it).
    assert_eq!(child.snapshot().state, ChildState::Failed);
    assert_eq!(child.snapshot().generation, 0);
    failpoints::remove("system.reserve");
    Worker::new(&started)
        .with_options(&group)
        .spawn()
        .unwrap()
        .ready()
        .await
        .unwrap();
    assert!(started.handles().len() == 1);
    assert!(system.shutdown(LIMIT).await.complete);
}

// ------------------------------------------- registry.before_register / unregister

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registration_racing_shutdown_leaves_no_entry() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "registry.before_register",
        FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-register", 1).unwrap();
    let started = Started::default();
    let mut worker = Worker::new(&started);
    worker.name = Some("fp-register-race");
    let registration = worker.registration.clone();
    let actor = worker.with_options(&group).spawn().unwrap();
    reached("registry.before_register", 1).await;
    assert!(system.shutdown(LIMIT).await.complete);
    assert_eq!(*registration.lock().unwrap(), Some(false));
    assert!(registry::whereis::<ActorRef<Worker>>("fp-register-race").is_none());
    assert!(within!(actor.ready()).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn injected_registration_error_leaves_no_entry() {
    let _scenario = FailScenario::setup();
    failpoints::configure("registry.before_register", Action::Error).unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-register-error", 1).unwrap();
    let started = Started::default();
    let mut worker = Worker::new(&started);
    worker.name = Some("fp-register-error");
    let registration = worker.registration.clone();
    worker
        .with_options(&group)
        .spawn()
        .unwrap()
        .ready()
        .await
        .unwrap();
    assert_eq!(*registration.lock().unwrap(), Some(false));
    assert!(registry::whereis::<ActorRef<Worker>>("fp-register-error").is_none());
    assert!(system.shutdown(LIMIT).await.complete);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_registers_only_after_old_entry_is_removed() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "registry.before_unregister",
        Action::Delay(Duration::from_millis(200)),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-unregister", 1).unwrap();
    let started = Started::default();
    let registrations = Arc::new(Mutex::new(Vec::new()));
    let mut tree = system.supervisor(config(5)).unwrap();
    let (s, r) = (started.clone(), registrations.clone());
    let child = tree
        .add(ChildSpec::new("worker", &group, move |_| {
            let (s, r) = (s.clone(), r.clone());
            async move {
                let mut worker = Worker::new(&s);
                worker.name = Some("fp-replaced");
                r.lock().unwrap().push(worker.registration.clone());
                Ok::<_, String>(worker)
            }
        }))
        .unwrap();
    let tree = within!(tree.start()).await.unwrap();
    child.wait_ready().await.unwrap().send(Crash).unwrap();
    let current = within!(child.wait_for_generation(1)).await.unwrap();
    assert!(failpoints::stats("registry.before_unregister").fired >= 1);
    let flags: Vec<_> = registrations
        .lock()
        .unwrap()
        .iter()
        .map(|r| *r.lock().unwrap())
        .collect();
    assert_eq!(flags, [Some(true), Some(true)]);
    let registered = registry::whereis::<ActorRef<Worker>>("fp-replaced").unwrap();
    assert_eq!(registered.id(), current.id());
    assert!(tree.shutdown(LIMIT).await.complete);
    assert!(system.shutdown(LIMIT).await.complete);
    assert!(registry::whereis::<ActorRef<Worker>>("fp-replaced").is_none());
}

// ---------------------------------------------- link.before_install / monitor

struct LinkTo(ChildHandle);
impl Message for LinkTo {
    type Result = ();
}
struct Watch(ChildHandle);
impl Message for Watch {
    type Result = ();
}
struct Linker {
    downs: tokio::sync::mpsc::UnboundedSender<ExitReason>,
}
impl Actor for Linker {}
impl Handler<LinkTo> for Linker {
    async fn handle(
        &mut self,
        msg: LinkTo,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        ctx: &Context<Self>,
    ) {
        ctx.link(&msg.0);
        reply.reply(());
    }
}
impl Handler<Watch> for Linker {
    async fn handle(
        &mut self,
        msg: Watch,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        ctx: &Context<Self>,
    ) {
        ctx.monitor(&msg.0);
        reply.reply(());
    }
}
impl Handler<Ping> for Linker {
    async fn handle(
        &mut self,
        _: Ping,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
        reply.reply(());
    }
}
impl Handler<Down> for Linker {
    async fn handle(
        &mut self,
        msg: Down,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
        let _ = self.downs.send(msg.reason);
        reply.reply(());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_exit_during_link_install_still_propagates() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "link.before_install",
        FailPoint::new(Action::Delay(Duration::from_millis(200))).times(1),
    )
    .unwrap();
    let (downs, _) = tokio::sync::mpsc::unbounded_channel();
    let linker = Linker { downs }.spawn();
    let target = Worker::new(&Started::default()).spawn();
    linker.send(LinkTo(target.child_handle())).unwrap();
    reached("link.before_install", 1).await;
    target.send(Crash).unwrap();
    assert!(matches!(
        within!(target.wait_exit()).await,
        ExitReason::Panic(_)
    ));
    // The link completes after the peer died; the exit must still arrive.
    tokio::time::timeout(LIMIT, linker.join()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn target_exit_during_monitor_install_delivers_noproc() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "monitor.before_install",
        FailPoint::new(Action::Delay(Duration::from_millis(200))).times(1),
    )
    .unwrap();
    let (downs, mut received) = tokio::sync::mpsc::unbounded_channel();
    let watcher = Linker { downs }.spawn();
    let target = Worker::new(&Started::default()).spawn();
    watcher.send(Watch(target.child_handle())).unwrap();
    reached("monitor.before_install", 1).await;
    target.send(Crash).unwrap();
    within!(target.wait_exit()).await;
    // The registration completes after the target's death point: exactly
    // one Down, carrying NoProc (E4).
    let reason = tokio::time::timeout(LIMIT, received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reason, ExitReason::NoProc);
    watcher.context().stop();
    within!(watcher.join()).await;
}

// ------------------------------------------------------------- actor.* (tasks)

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn injected_started_panic_is_an_abnormal_exit_seen_by_monitors() {
    let _scenario = FailScenario::setup();
    let (downs, mut received) = tokio::sync::mpsc::unbounded_channel();
    let watcher = Linker { downs }.spawn();
    // The watcher must be past started() before the site is armed.
    watcher.request(Ping).await.unwrap();
    failpoints::configure(
        "actor.before_started",
        FailPoint::new(Action::Panic).times(1),
    )
    .unwrap();
    let started = Started::default();
    let target = Worker::new(&started).spawn();
    watcher.send(Watch(target.child_handle())).unwrap();
    match within!(target.wait_exit()).await {
        ExitReason::Panic(message) => assert!(message.contains("actor.before_started")),
        other => panic!("expected panic exit, got {other:?}"),
    }
    assert!(started.handles().is_empty());
    // The monitor races the target's death point: before it, the Down
    // carries the panic; after it, NoProc.
    let reason = tokio::time::timeout(LIMIT, received.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(reason, ExitReason::Panic(_) | ExitReason::NoProc),
        "got {reason:?}"
    );
    watcher.context().stop();
    within!(watcher.join()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readiness_racing_shutdown_is_not_published() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "actor.after_started_before_ready",
        FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-ready", 1).unwrap();
    let actor = Worker::new(&Started::default())
        .with_options(&group)
        .spawn()
        .unwrap();
    reached("actor.after_started_before_ready", 1).await;
    assert!(system.shutdown(LIMIT).await.complete);
    assert!(within!(actor.ready()).await.is_err());
    assert!(actor.exit_reason().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_stopped_reports_at_deadline_then_completes() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "actor.before_stopped",
        FailPoint::new(Action::Delay(Duration::from_millis(400))).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-stopped", 1).unwrap();
    let mut worker = Worker::new(&Started::default());
    worker.trap = true;
    let actor = worker.with_options(&group).spawn().unwrap();
    within!(actor.ready()).await.unwrap();
    let report = system.shutdown(Duration::from_millis(100)).await;
    assert!(!report.complete);
    assert_eq!(report.unfinished_actors, [actor.id()]);
    let report = report.wait(LIMIT).await;
    assert!(report.complete);
    // The kill at grace arrived while stopped() ran: it finishes, but the
    // reason becomes Killed (E1).
    assert_eq!(actor.exit_reason(), Some(ExitReason::Killed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn injected_stopped_panic_restarts_transient_child() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "actor.before_stopped",
        FailPoint::new(Action::Panic).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-stopped-panic", 1).unwrap();
    let started = Started::default();
    let mut tree = system.supervisor(config(5)).unwrap();
    let s = started.clone();
    let child = tree
        .add(
            ChildSpec::new("worker", &group, move |_| {
                let s = s.clone();
                async move { Ok::<_, String>(Worker::new(&s)) }
            })
            .restart(spawned_concurrency::supervision::RestartMode::Transient),
        )
        .unwrap();
    let tree = within!(tree.start()).await.unwrap();
    // A normal stop whose stopped() panics is abnormal, so Transient restarts.
    child.wait_ready().await.unwrap().context().stop();
    within!(child.wait_for_generation(1)).await.unwrap();
    assert!(matches!(
        child.snapshot().last_exit,
        Some(ExitReason::Panic(_))
    ));
    assert!(tree.shutdown(LIMIT).await.complete);
    assert!(system.shutdown(LIMIT).await.complete);
}

// ------------------------------------------------------ coordinator panics

// `run_supervisor` and the ActorSystem shutdown coordinator are panic-guarded:
// a panic there (only reachable through a framework bug) is reported and
// followed by an emergency stop-and-join, so shutdown still completes. These
// were ignored known-gap reproductions before v0.7.1.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervisor_coordinator_panic_is_reported_and_contained() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "shutdown.before_stop_child",
        FailPoint::new(Action::Panic).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-gap-supervisor", 1).unwrap();
    let mut tree = system.supervisor(config(5)).unwrap();
    let started = Started::default();
    let child = tree
        .add(ChildSpec::new("worker", &group, move |_| {
            let s = started.clone();
            async move { Ok::<_, String>(Worker::new(&s)) }
        }))
        .unwrap();
    let tree = within!(tree.start()).await.unwrap();
    child.wait_ready().await.unwrap();
    let report = tree.shutdown(LIMIT).await;
    let failure = report.failure.as_ref().expect("no failure reported");
    assert!(failure.contains("coordinator panicked"), "{failure}");
    assert_ne!(child.snapshot().state, ChildState::Running);
    assert!(system.shutdown(LIMIT).await.complete);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_shutdown_coordinator_panic_is_reported_and_contained() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "system.shutdown_before_target",
        FailPoint::new(Action::Panic).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("fp-gap-system", 1).unwrap();
    let actor = Worker::new(&Started::default())
        .with_options(&group)
        .spawn()
        .unwrap();
    within!(actor.ready()).await.unwrap();
    let report = system.shutdown(LIMIT).await;
    assert!(report.complete);
    assert!(
        report
            .coordinator_failures
            .iter()
            .any(|f| f.contains("system shutdown coordinator panicked")),
        "{:?}",
        report.coordinator_failures
    );
}

// ------------------------------------------------------------ actor.* (threads)

// ------------------------------------------------- actor.at_death (D fence)

/// Holds deferred tokens for an outside replier.
#[derive(Default)]
struct Holder;
struct Hold(std::sync::mpsc::Sender<spawned_concurrency::ReplyTo<u32>>);
impl Message for Hold {
    type Result = u32;
}
impl Actor for Holder {}
impl Handler<Hold> for Holder {
    async fn handle(
        &mut self,
        msg: Hold,
        reply: spawned_concurrency::PendingReply<'_, u32>,
        _: &Context<Self>,
    ) {
        msg.0.send(reply.defer().unwrap()).unwrap();
    }
}
impl Handler<Ping> for Holder {
    async fn handle(
        &mut self,
        _: Ping,
        _: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
    }
}

/// Review P1 (Codex 4): once `NoProc` is observable (a send to the dead
/// owner fails), an external `ReplyTo::reply` must not succeed: the caller
/// gets the owner's final reason. Replies were admitted until the registry
/// closed the slot, after D: a reply could land after `NoProc`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_reply_succeeds_after_noproc_is_observable() {
    let _scenario = FailScenario::setup();
    let holder = Holder.spawn();
    let (tokens, token) = std::sync::mpsc::channel();
    let caller = holder
        .send_request(Hold(tokens), spawned_concurrency::DEFAULT_REQUEST_TIMEOUT)
        .unwrap();
    let token = token.recv_timeout(LIMIT).unwrap();
    failpoints::configure(
        "actor.at_death",
        FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
    )
    .unwrap();
    holder.context().stop();
    let began = Instant::now();
    while holder.send(Ping).is_ok() {
        assert!(began.elapsed() < LIMIT, "the owner never died");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    // `NoProc` is observable: the death point passed.
    let delivery = token.reply(7);
    assert_ne!(
        delivery,
        spawned_concurrency::Delivery::Delivered,
        "a reply succeeded after NoProc was observable"
    );
    assert!(
        matches!(
            caller.await,
            Err(spawned_concurrency::ActorError::ActorStopped(
                ExitReason::Normal
            ))
        ),
        "the caller did not get the final reason"
    );
    holder.join().await;
}

// ---------------------------------------- actor.exit_before_deliver (fence)

/// Traps exits and records them in arrival order.
struct Recorder(Arc<Mutex<Vec<(spawned_concurrency::ActorId, ExitReason)>>>);
impl Actor for Recorder {
    async fn started(&mut self, ctx: &Context<Self>) {
        ctx.trap_exit(true);
    }
    async fn exit_received(&mut self, exit: spawned_concurrency::Exit, _: &Context<Self>) {
        self.0.lock().unwrap().push((exit.from, exit.reason));
    }
}
impl Handler<Ping> for Recorder {
    async fn handle(
        &mut self,
        _: Ping,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
        reply.reply(());
    }
}
struct SignalSender;
impl Actor for SignalSender {}
impl Handler<LinkTo> for SignalSender {
    async fn handle(
        &mut self,
        msg: LinkTo,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        ctx: &Context<Self>,
    ) {
        ctx.link(&msg.0);
        reply.reply(());
    }
}

/// Review P1 (Codex 10): a signal a cloned context sends before its
/// sender's death reaches the target before the sender's death notice
/// (`ExitAfterMessages`, OTP's per-pair signal order). A helper passed the
/// sender-lifetime check, paused, and delivered after the death notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exit_signal_is_not_overtaken_by_its_senders_death_notice() {
    let _scenario = FailScenario::setup();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorder = Recorder(seen.clone()).spawn();
    recorder.request(Ping).await.unwrap(); // trapping now
    let sender = SignalSender.spawn();
    sender
        .request(LinkTo(recorder.child_handle()))
        .await
        .unwrap();
    failpoints::configure(
        "actor.exit_before_deliver",
        FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
    )
    .unwrap();
    let ctx = sender.context();
    let target = recorder.child_handle();
    let helper = std::thread::spawn(move || ctx.exit(&target, ExitReason::Shutdown(None)));
    reached("actor.exit_before_deliver", 1).await;
    // The sender dies while its helper's signal is in flight.
    sender.context().stop();
    let began = Instant::now();
    while seen.lock().unwrap().len() < 2 {
        assert!(
            began.elapsed() < LIMIT,
            "exits seen: {:?}",
            seen.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    helper.join().unwrap();
    let reasons: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, r)| r.clone())
        .collect();
    assert_eq!(
        reasons,
        [ExitReason::Shutdown(None), ExitReason::Normal],
        "the death notice overtook the sender's own signal"
    );
    recorder.context().stop();
    recorder.join().await;
}

// ---------------------------------- monitor.down_before_dispatch (flush)

struct WatchDown(ChildHandle);
impl Message for WatchDown {
    type Result = spawned_concurrency::MonitorRef;
}

/// Monitors on request and counts the `Down`s its handler runs.
struct Observer(Arc<AtomicUsize>);
impl Actor for Observer {}
impl Handler<WatchDown> for Observer {
    async fn handle(
        &mut self,
        msg: WatchDown,
        reply: spawned_concurrency::PendingReply<'_, spawned_concurrency::MonitorRef>,
        ctx: &Context<Self>,
    ) {
        reply.reply(ctx.monitor(&msg.0));
    }
}
impl Handler<Down> for Observer {
    async fn handle(
        &mut self,
        _: Down,
        _: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
impl Handler<Ping> for Observer {
    async fn handle(
        &mut self,
        _: Ping,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
        reply.reply(());
    }
}
struct Quiet;
impl Actor for Quiet {}

/// OTP `demonitor(Ref, [flush])`: a `demonitor` on another thread returns
/// while the observer is dispatching the monitor's `Down` (paused before the
/// flush check); the `Down` never reaches `Handler<Down>`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn demonitor_flushes_a_down_in_dispatch() {
    let _scenario = FailScenario::setup();
    let handled = Arc::new(AtomicUsize::new(0));
    let observer = Observer(handled.clone()).spawn();
    let target = Quiet.spawn();
    let monitor = observer
        .request(WatchDown(target.child_handle()))
        .await
        .unwrap();
    failpoints::configure(
        "monitor.down_before_dispatch",
        FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
    )
    .unwrap();
    target.context().stop();
    target.join().await;
    reached("monitor.down_before_dispatch", 1).await;
    observer.context().demonitor(monitor);
    // FIFO, one turn at a time: the Down's dispatch finished before this.
    observer.request(Ping).await.unwrap();
    assert_eq!(
        handled.load(Ordering::SeqCst),
        0,
        "a Down was handled after demonitor returned"
    );
    observer.context().stop();
    observer.join().await;
}

// ------------------------------------- death-boundary discharge (final review)

type SharedReceiver = Arc<Mutex<Option<spawned_concurrency::ReplyReceiver<()>>>>;

/// An unread reply whose destructor waits (at most 3 s) for a queued
/// caller's answer and records whether it came.
struct WaitsForCaller {
    caller: SharedReceiver,
    answered: Arc<AtomicUsize>,
}
impl Drop for WaitsForCaller {
    fn drop(&mut self) {
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(3) {
            if let Some(receiver) = self.caller.lock().unwrap().as_mut() {
                if receiver.try_recv().is_some() {
                    self.answered.store(1, Ordering::SeqCst);
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
/// Deferred, then answered at once with a `WaitsForCaller` nobody reads.
struct AnswerLater(WaitsForCaller);
impl Message for AnswerLater {
    type Result = WaitsForCaller;
}
/// Blocks the actor until released; reports entry.
struct Gate(std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>);
impl Message for Gate {
    type Result = ();
}
struct Answer;
impl Message for Answer {
    type Result = ();
}
struct Discharger;
impl Actor for Discharger {}
impl Handler<AnswerLater> for Discharger {
    async fn handle(
        &mut self,
        msg: AnswerLater,
        reply: spawned_concurrency::PendingReply<'_, WaitsForCaller>,
        _: &Context<Self>,
    ) {
        reply.defer().unwrap().reply(msg.0);
    }
}
impl Handler<Gate> for Discharger {
    async fn handle(
        &mut self,
        msg: Gate,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
        let _ = msg.1.send(());
        let _ = msg.0.recv_timeout(LIMIT);
        reply.reply(());
    }
}
impl Handler<Answer> for Discharger {
    async fn handle(
        &mut self,
        _: Answer,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
        reply.reply(());
    }
}

/// Final review (Codex P1 1): the death point's close holds an upgraded,
/// already-answered deferred slot while its caller drops the receiver. The
/// close's reference was then the last: the unread reply's destructor ran
/// inside the close, before the queued caller was answered (and here waited
/// for that answer). Every slot the discharge meets is now retained until
/// every caller is answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unread_reply_is_destroyed_after_every_caller_is_answered() {
    let _scenario = FailScenario::setup();
    let actor = Discharger.spawn();
    let caller: SharedReceiver = Arc::default();
    let answered = Arc::new(AtomicUsize::new(0));
    let unread = actor
        .send_request(
            AnswerLater(WaitsForCaller {
                caller: caller.clone(),
                answered: answered.clone(),
            }),
            spawned_concurrency::Deadline::Never,
        )
        .unwrap();
    let (release, gate) = std::sync::mpsc::channel();
    let (entered_tx, entered) = std::sync::mpsc::channel();
    actor.send(Gate(gate, entered_tx)).unwrap();
    entered.recv_timeout(LIMIT).unwrap(); // AnswerLater was handled
    *caller.lock().unwrap() = Some(
        actor
            .send_request(Answer, spawned_concurrency::Deadline::Never)
            .unwrap(),
    );
    failpoints::configure(
        "reply.close_upgraded",
        FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
    )
    .unwrap();
    actor.context().stop();
    release.send(()).unwrap();
    reached("reply.close_upgraded", 1).await;
    // The caller gives up on its unread reply while the close holds it.
    drop(unread);
    tokio::time::timeout(LIMIT * 2, actor.join()).await.unwrap();
    assert_eq!(
        answered.load(Ordering::SeqCst),
        1,
        "an unread reply was destroyed before every caller was answered"
    );
}

/// Final review (Codex P1 3): the discharge batch wakes parked blocking
/// receivers before any arbitrary waker. Caller A's waker waits for caller
/// B, parked in `recv()`, to return; B used to be notified only after A's
/// waker, so neither proceeded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parked_receivers_wake_before_any_waker() {
    use std::task::{Wake, Waker};
    struct WaitForB(Arc<AtomicUsize>, Arc<AtomicUsize>);
    impl Wake for WaitForB {
        fn wake(self: Arc<Self>) {
            let began = Instant::now();
            while began.elapsed() < Duration::from_secs(3) {
                if self.0.load(Ordering::SeqCst) == 1 {
                    self.1.store(1, Ordering::SeqCst);
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
    let _scenario = FailScenario::setup();
    let actor = Discharger.spawn();
    let (release, gate) = std::sync::mpsc::channel();
    let (entered_tx, entered) = std::sync::mpsc::channel();
    actor.send(Gate(gate, entered_tx)).unwrap();
    entered.recv_timeout(LIMIT).unwrap();
    let never = spawned_concurrency::Deadline::Never;
    let a = actor.send_request(Answer, never).unwrap();
    let b = actor.send_request(Answer, never).unwrap();
    let (b_returned, a_saw_b) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let waker = Waker::from(Arc::new(WaitForB(b_returned.clone(), a_saw_b.clone())));
    let mut a = Box::pin(std::future::IntoFuture::into_future(a));
    assert!(
        std::future::Future::poll(a.as_mut(), &mut std::task::Context::from_waker(&waker))
            .is_pending()
    );
    failpoints::configure("reply.recv_parked", FailPoint::new(Action::Off)).unwrap();
    let parked = {
        let b_returned = b_returned.clone();
        std::thread::spawn(move || {
            let _ = b.recv();
            b_returned.store(1, Ordering::SeqCst);
        })
    };
    reached("reply.recv_parked", 1).await; // B is parked in recv()
    actor.context().stop();
    release.send(()).unwrap();
    tokio::time::timeout(LIMIT * 2, actor.join()).await.unwrap();
    parked.join().unwrap();
    assert_eq!(
        a_saw_b.load(Ordering::SeqCst),
        1,
        "a parked blocking receiver was woken only after another caller's waker"
    );
}

// ------------------------------- job.emit_due (exit holds payload drops)

/// A message whose destructor records, when it starts, whether a queued
/// caller was already answered.
struct Probe {
    caller: SharedReceiver,
    answered: Arc<AtomicUsize>,
    started: std::sync::mpsc::Sender<()>,
}
impl Drop for Probe {
    fn drop(&mut self) {
        if let Some(receiver) = self.caller.lock().unwrap().as_mut() {
            if receiver.try_recv().is_some() {
                self.answered.store(1, Ordering::SeqCst);
            }
        }
        let _ = self.started.send(());
    }
}
struct Probed(#[allow(dead_code)] Probe);
impl Message for Probed {
    type Result = ();
}
/// Its `stopped()` waits for the test's release.
struct SlowStop(std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>);
struct ScheduleProbe(Probe, std::sync::mpsc::Sender<()>);
impl Message for ScheduleProbe {
    type Result = ();
}
impl Actor for SlowStop {
    async fn stopped(&mut self, _: &Context<Self>) {
        let _ = self.1.send(());
        let _ = self.0.recv_timeout(LIMIT);
    }
}
impl Handler<ScheduleProbe> for SlowStop {
    async fn handle(
        &mut self,
        msg: ScheduleProbe,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        ctx: &Context<Self>,
    ) {
        let ScheduleProbe(probe, scheduled) = msg;
        ctx.pipe(
            spawned_concurrency::tasks::JobOptions::new(),
            move |job| async move {
                let at = spawned_concurrency::Instant::now() + Duration::from_millis(100);
                job.emit_at(at, Probed(probe)).await.unwrap();
                let _ = scheduled.send(());
                job.cancelled().await;
            },
            |_| Answer,
        )
        .unwrap();
        reply.reply(());
    }
}
impl Handler<Gate> for SlowStop {
    async fn handle(
        &mut self,
        msg: Gate,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
        let _ = msg.1.send(());
        let _ = msg.0.recv_timeout(LIMIT);
        reply.reply(());
    }
}
impl Handler<Answer> for SlowStop {
    async fn handle(
        &mut self,
        _: Answer,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
        reply.reply(());
    }
}
impl Handler<Probed> for SlowStop {
    async fn handle(
        &mut self,
        _: Probed,
        _: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
    }
}

/// Final review (agy P1 1): a scheduled `emit_at` that comes due while the
/// owner runs `stopped()` (its jobs already cancelled) is refused, and its
/// payload used to be destroyed right there on the deadline service, before
/// the queued caller was answered. The owner's payload drops are now held
/// from the start of its exit until every caller is answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emit_due_during_exit_is_destroyed_after_every_caller_is_answered() {
    let _scenario = FailScenario::setup();
    let (stop_release, stop_gate) = std::sync::mpsc::channel();
    let (stopping_tx, stopping) = std::sync::mpsc::channel();
    let actor = SlowStop(stop_gate, stopping_tx).spawn();
    let caller: SharedReceiver = Arc::default();
    let answered = Arc::new(AtomicUsize::new(0));
    let (started_tx, started) = std::sync::mpsc::channel();
    let (scheduled_tx, scheduled) = std::sync::mpsc::channel();
    let probe = Probe {
        caller: caller.clone(),
        answered: answered.clone(),
        started: started_tx,
    };
    actor
        .request(ScheduleProbe(probe, scheduled_tx))
        .await
        .unwrap();
    scheduled.recv_timeout(LIMIT).unwrap(); // the emit is armed
    let (release, gate) = std::sync::mpsc::channel();
    let (entered_tx, entered) = std::sync::mpsc::channel();
    actor.send(Gate(gate, entered_tx)).unwrap();
    entered.recv_timeout(LIMIT).unwrap();
    *caller.lock().unwrap() = Some(
        actor
            .send_request(Answer, spawned_concurrency::Deadline::Never)
            .unwrap(),
    );
    failpoints::configure("job.emit_due", FailPoint::new(Action::Off)).unwrap();
    actor.context().stop();
    release.send(()).unwrap();
    stopping.recv_timeout(LIMIT).unwrap(); // in stopped(), jobs cancelled
                                           // The emit came due during stopped(). Its payload must not be destroyed
                                           // now: give a wrong implementation the chance to, then let stopped()
                                           // return.
    reached("job.emit_due", 1).await;
    let _ = started.recv_timeout(Duration::from_millis(500));
    stop_release.send(()).unwrap();
    tokio::time::timeout(LIMIT * 2, actor.join()).await.unwrap();
    assert_eq!(
        answered.load(Ordering::SeqCst),
        1,
        "a scheduled emit's payload was destroyed before every caller was answered"
    );
}

mod native {
    use super::*;
    use spawned_concurrency::threads::{
        Actor as NativeActor, ActorStart as _, Context as NativeContext, Handler as NativeHandler,
    };

    struct Target;
    impl NativeActor for Target {}
    impl NativeHandler<Crash> for Target {
        fn handle(
            &mut self,
            _: Crash,
            _reply: spawned_concurrency::PendingReply<'_, ()>,
            _: &NativeContext<Self>,
        ) {
            panic!("injected native failure");
        }
    }
    /// Holds deferred tokens for an outside replier (threads mode).
    struct NativeHolder;
    impl NativeActor for NativeHolder {}
    impl NativeHandler<Hold> for NativeHolder {
        fn handle(
            &mut self,
            msg: Hold,
            reply: spawned_concurrency::PendingReply<'_, u32>,
            _: &NativeContext<Self>,
        ) {
            msg.0.send(reply.defer().unwrap()).unwrap();
        }
    }
    impl NativeHandler<Ping> for NativeHolder {
        fn handle(
            &mut self,
            _: Ping,
            _: spawned_concurrency::PendingReply<'_, ()>,
            _: &NativeContext<Self>,
        ) {
        }
    }

    /// Review P1 (Codex 4), threads mode: no external reply succeeds once
    /// `NoProc` is observable.
    #[test]
    fn no_reply_succeeds_after_noproc_is_observable() {
        let _scenario = FailScenario::setup();
        let holder = NativeHolder.spawn();
        let (tokens, token) = std::sync::mpsc::channel();
        let caller = holder
            .send_request(Hold(tokens), spawned_concurrency::DEFAULT_REQUEST_TIMEOUT)
            .unwrap();
        let token = token.recv_timeout(LIMIT).unwrap();
        failpoints::configure(
            "actor.at_death",
            FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
        )
        .unwrap();
        holder.context().stop();
        let began = Instant::now();
        while holder.send(Ping).is_ok() {
            assert!(began.elapsed() < LIMIT, "the owner never died");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_ne!(
            token.reply(7),
            spawned_concurrency::Delivery::Delivered,
            "a reply succeeded after NoProc was observable"
        );
        assert!(
            matches!(
                caller.recv(),
                Err(spawned_concurrency::ActorError::ActorStopped(
                    ExitReason::Normal
                ))
            ),
            "the caller did not get the final reason"
        );
        holder.join();
    }

    /// Traps exits and records them (threads mode).
    struct NativeRecorder(Arc<Mutex<Vec<ExitReason>>>);
    impl NativeActor for NativeRecorder {
        fn started(&mut self, ctx: &NativeContext<Self>) {
            ctx.trap_exit(true);
        }
        fn exit_received(&mut self, exit: spawned_concurrency::Exit, _: &NativeContext<Self>) {
            self.0.lock().unwrap().push(exit.reason);
        }
    }
    struct NativeSender;
    impl NativeActor for NativeSender {}
    impl NativeHandler<LinkTo> for NativeSender {
        fn handle(
            &mut self,
            msg: LinkTo,
            reply: spawned_concurrency::PendingReply<'_, ()>,
            ctx: &NativeContext<Self>,
        ) {
            ctx.link(&msg.0);
            reply.reply(());
        }
    }

    /// Review P1 (Codex 10), threads mode: a cloned context's signal sent
    /// before its actor's death reaches the target before the death notice.
    #[test]
    fn an_exit_signal_is_not_overtaken_by_its_senders_death_notice() {
        let _scenario = FailScenario::setup();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = NativeRecorder(seen.clone()).spawn();
        let sender = NativeSender.spawn();
        sender.request(LinkTo(recorder.child_handle())).unwrap();
        failpoints::configure(
            "actor.exit_before_deliver",
            FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
        )
        .unwrap();
        let ctx = sender.context();
        let target = recorder.child_handle();
        let helper = std::thread::spawn(move || ctx.exit(&target, ExitReason::Shutdown(None)));
        let began = Instant::now();
        while failpoints::stats("actor.exit_before_deliver").hits < 1 {
            assert!(began.elapsed() < LIMIT);
            std::thread::sleep(Duration::from_millis(1));
        }
        sender.context().stop();
        while seen.lock().unwrap().len() < 2 {
            assert!(
                began.elapsed() < LIMIT,
                "exits seen: {:?}",
                seen.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        helper.join().unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [ExitReason::Shutdown(None), ExitReason::Normal],
            "the death notice overtook the sender's own signal"
        );
        recorder.context().stop();
        recorder.join();
    }

    struct Peer;
    impl NativeActor for Peer {}
    impl NativeHandler<LinkTo> for Peer {
        fn handle(
            &mut self,
            msg: LinkTo,
            reply: spawned_concurrency::PendingReply<'_, ()>,
            ctx: &NativeContext<Self>,
        ) {
            ctx.link(&msg.0);
            reply.reply(());
        }
    }

    #[test]
    fn injected_started_panic_is_an_abnormal_exit() {
        let _scenario = FailScenario::setup();
        failpoints::configure(
            "actor.before_started",
            FailPoint::new(Action::Panic).times(1),
        )
        .unwrap();
        let actor = Target.spawn();
        match actor.wait_exit() {
            ExitReason::Panic(message) => assert!(message.contains("actor.before_started")),
            other => panic!("expected panic exit, got {other:?}"),
        }
    }

    #[test]
    fn slow_stopped_still_completes_join() {
        let _scenario = FailScenario::setup();
        failpoints::configure(
            "actor.before_stopped",
            FailPoint::new(Action::Delay(Duration::from_millis(100))).times(1),
        )
        .unwrap();
        let actor = Target.spawn();
        // A ctx.stop() inside started() is Init::stop (no stopped()): stop
        // the running actor.
        actor.ready().unwrap();
        let began = Instant::now();
        actor.context().stop();
        actor.join();
        assert!(began.elapsed() >= Duration::from_millis(100));
        assert_eq!(actor.exit_reason(), Some(ExitReason::Normal));
    }

    #[test]
    fn peer_exit_during_link_install_still_propagates() {
        let _scenario = FailScenario::setup();
        failpoints::configure(
            "link.before_install",
            FailPoint::new(Action::Delay(Duration::from_millis(200))).times(1),
        )
        .unwrap();
        let peer = Peer.spawn();
        let target = Target.spawn();
        peer.send(LinkTo(target.child_handle())).unwrap();
        let began = Instant::now();
        while failpoints::stats("link.before_install").hits < 1 {
            assert!(began.elapsed() < LIMIT);
            std::thread::sleep(Duration::from_millis(2));
        }
        target.send(Crash).unwrap();
        assert!(matches!(target.wait_exit(), ExitReason::Panic(_)));
        let joined = std::thread::spawn(move || peer.join());
        let began = Instant::now();
        while !joined.is_finished() {
            assert!(began.elapsed() < LIMIT, "linked peer did not stop");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    struct NativeObserver(Arc<AtomicUsize>);
    impl NativeActor for NativeObserver {}
    impl NativeHandler<WatchDown> for NativeObserver {
        fn handle(
            &mut self,
            msg: WatchDown,
            reply: spawned_concurrency::reply::PendingReply<'_, spawned_concurrency::MonitorRef>,
            ctx: &NativeContext<Self>,
        ) {
            reply.reply(ctx.monitor(&msg.0));
        }
    }
    impl NativeHandler<Down> for NativeObserver {
        fn handle(
            &mut self,
            _: Down,
            _: spawned_concurrency::reply::PendingReply<'_, ()>,
            _: &NativeContext<Self>,
        ) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl NativeHandler<Ping> for NativeObserver {
        fn handle(
            &mut self,
            _: Ping,
            reply: spawned_concurrency::reply::PendingReply<'_, ()>,
            _: &NativeContext<Self>,
        ) {
            reply.reply(());
        }
    }
    struct NativeQuiet;
    impl NativeActor for NativeQuiet {}

    /// Threads mode: a `demonitor` on another thread returns while the
    /// observer dispatches the monitor's `Down`; it is never handled.
    #[test]
    fn demonitor_flushes_a_down_in_dispatch() {
        let _scenario = FailScenario::setup();
        let handled = Arc::new(AtomicUsize::new(0));
        let observer = NativeObserver(handled.clone()).spawn();
        let target = NativeQuiet.spawn();
        let monitor = observer.request(WatchDown(target.child_handle())).unwrap();
        failpoints::configure(
            "monitor.down_before_dispatch",
            FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
        )
        .unwrap();
        target.context().stop();
        target.join();
        let began = Instant::now();
        while failpoints::stats("monitor.down_before_dispatch").hits < 1 {
            assert!(began.elapsed() < LIMIT, "the Down was not dispatched");
            std::thread::sleep(Duration::from_millis(2));
        }
        observer.context().demonitor(monitor);
        observer.request(Ping).unwrap();
        assert_eq!(
            handled.load(Ordering::SeqCst),
            0,
            "a Down was handled after demonitor returned"
        );
        observer.context().stop();
        observer.join();
    }

    struct NativeDischarger;
    impl NativeActor for NativeDischarger {}
    impl NativeHandler<AnswerLater> for NativeDischarger {
        fn handle(
            &mut self,
            msg: AnswerLater,
            reply: spawned_concurrency::reply::PendingReply<'_, WaitsForCaller>,
            _: &NativeContext<Self>,
        ) {
            reply.defer().unwrap().reply(msg.0);
        }
    }
    impl NativeHandler<Gate> for NativeDischarger {
        fn handle(
            &mut self,
            msg: Gate,
            reply: spawned_concurrency::reply::PendingReply<'_, ()>,
            _: &NativeContext<Self>,
        ) {
            let _ = msg.1.send(());
            let _ = msg.0.recv_timeout(LIMIT);
            reply.reply(());
        }
    }
    impl NativeHandler<Answer> for NativeDischarger {
        fn handle(
            &mut self,
            _: Answer,
            reply: spawned_concurrency::reply::PendingReply<'_, ()>,
            _: &NativeContext<Self>,
        ) {
            reply.reply(());
        }
    }
    fn wait_hits(site: &str) {
        let began = Instant::now();
        while failpoints::stats(site).hits < 1 {
            assert!(began.elapsed() < LIMIT, "site {site} not reached");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Threads mode of `an_unread_reply_is_destroyed_after_every_caller_is_answered`.
    #[test]
    fn an_unread_reply_is_destroyed_after_every_caller_is_answered() {
        let _scenario = FailScenario::setup();
        let actor = NativeDischarger.spawn();
        let caller: SharedReceiver = Arc::default();
        let answered = Arc::new(AtomicUsize::new(0));
        let unread = actor
            .send_request(
                AnswerLater(WaitsForCaller {
                    caller: caller.clone(),
                    answered: answered.clone(),
                }),
                spawned_concurrency::Deadline::Never,
            )
            .unwrap();
        let (release, gate) = std::sync::mpsc::channel();
        let (entered_tx, entered) = std::sync::mpsc::channel();
        actor.send(Gate(gate, entered_tx)).unwrap();
        entered.recv_timeout(LIMIT).unwrap();
        *caller.lock().unwrap() = Some(
            actor
                .send_request(Answer, spawned_concurrency::Deadline::Never)
                .unwrap(),
        );
        failpoints::configure(
            "reply.close_upgraded",
            FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
        )
        .unwrap();
        actor.context().stop();
        release.send(()).unwrap();
        wait_hits("reply.close_upgraded");
        drop(unread);
        actor.join();
        assert_eq!(
            answered.load(Ordering::SeqCst),
            1,
            "an unread reply was destroyed before every caller was answered"
        );
    }

    /// Threads mode of `parked_receivers_wake_before_any_waker`.
    #[test]
    fn parked_receivers_wake_before_any_waker() {
        use std::task::{Wake, Waker};
        struct WaitForB(Arc<AtomicUsize>, Arc<AtomicUsize>);
        impl Wake for WaitForB {
            fn wake(self: Arc<Self>) {
                let began = Instant::now();
                while began.elapsed() < Duration::from_secs(3) {
                    if self.0.load(Ordering::SeqCst) == 1 {
                        self.1.store(1, Ordering::SeqCst);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        let _scenario = FailScenario::setup();
        let actor = NativeDischarger.spawn();
        let (release, gate) = std::sync::mpsc::channel();
        let (entered_tx, entered) = std::sync::mpsc::channel();
        actor.send(Gate(gate, entered_tx)).unwrap();
        entered.recv_timeout(LIMIT).unwrap();
        let never = spawned_concurrency::Deadline::Never;
        let a = actor.send_request(Answer, never).unwrap();
        let b = actor.send_request(Answer, never).unwrap();
        let (b_returned, a_saw_b) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::new(WaitForB(b_returned.clone(), a_saw_b.clone())));
        let mut a = Box::pin(std::future::IntoFuture::into_future(a));
        assert!(
            std::future::Future::poll(a.as_mut(), &mut std::task::Context::from_waker(&waker))
                .is_pending()
        );
        failpoints::configure("reply.recv_parked", FailPoint::new(Action::Off)).unwrap();
        let parked = {
            let b_returned = b_returned.clone();
            std::thread::spawn(move || {
                let _ = b.recv();
                b_returned.store(1, Ordering::SeqCst);
            })
        };
        wait_hits("reply.recv_parked");
        actor.context().stop();
        release.send(()).unwrap();
        actor.join();
        parked.join().unwrap();
        assert_eq!(
            a_saw_b.load(Ordering::SeqCst),
            1,
            "a parked blocking receiver was woken only after another caller's waker"
        );
    }

    /// Final review (Codex P2 4): dropping an unused blocking-job permit
    /// returns its native slot on the dropping thread. With the parked
    /// thread held at its exit (`job.native_worker_unused`), the next
    /// reservation at `MAX_NATIVE_JOBS = 1` must still succeed; the slot
    /// used to be released only when that thread ended.
    #[test]
    fn an_unused_permit_returns_its_slot_without_its_thread() {
        struct One;
        impl NativeActor for One {
            const MAX_NATIVE_JOBS: Option<usize> = Some(1);
        }
        let _scenario = FailScenario::setup();
        failpoints::configure(
            "job.native_worker_unused",
            FailPoint::new(Action::Delay(Duration::from_millis(500))).times(1),
        )
        .unwrap();
        let owner = One.spawn();
        let ctx = owner.context();
        let opts = spawned_concurrency::threads::JobOptions::new;
        drop(ctx.reserve_blocking_job(opts()).unwrap());
        wait_hits("job.native_worker_unused"); // the old thread is held
        let again = ctx.reserve_blocking_job(opts());
        assert!(
            again.is_ok(),
            "the slot waited for the unused permit's thread: {again:?}"
        );
        drop(again);
        ctx.stop();
        owner.join();
    }

    struct NativeSlowStop(std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>);
    impl NativeActor for NativeSlowStop {
        fn stopped(&mut self, _: &NativeContext<Self>) {
            let _ = self.1.send(());
            let _ = self.0.recv_timeout(LIMIT);
        }
    }
    impl NativeHandler<ScheduleProbe> for NativeSlowStop {
        fn handle(
            &mut self,
            msg: ScheduleProbe,
            reply: spawned_concurrency::reply::PendingReply<'_, ()>,
            ctx: &NativeContext<Self>,
        ) {
            let ScheduleProbe(probe, scheduled) = msg;
            ctx.pipe_blocking(
                spawned_concurrency::threads::JobOptions::new(),
                move |job| {
                    let at = spawned_concurrency::Instant::now() + Duration::from_millis(100);
                    job.emit_at_blocking(at, Probed(probe)).unwrap();
                    let _ = scheduled.send(());
                    while !job.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                },
                |_| Answer,
            )
            .unwrap();
            reply.reply(());
        }
    }
    impl NativeHandler<Gate> for NativeSlowStop {
        fn handle(
            &mut self,
            msg: Gate,
            reply: spawned_concurrency::reply::PendingReply<'_, ()>,
            _: &NativeContext<Self>,
        ) {
            let _ = msg.1.send(());
            let _ = msg.0.recv_timeout(LIMIT);
            reply.reply(());
        }
    }
    impl NativeHandler<Answer> for NativeSlowStop {
        fn handle(
            &mut self,
            _: Answer,
            reply: spawned_concurrency::reply::PendingReply<'_, ()>,
            _: &NativeContext<Self>,
        ) {
            reply.reply(());
        }
    }
    impl NativeHandler<Probed> for NativeSlowStop {
        fn handle(
            &mut self,
            _: Probed,
            _: spawned_concurrency::reply::PendingReply<'_, ()>,
            _: &NativeContext<Self>,
        ) {
        }
    }

    /// Threads mode of `emit_due_during_exit_is_destroyed_after_every_caller_is_answered`.
    #[test]
    fn emit_due_during_exit_is_destroyed_after_every_caller_is_answered() {
        let _scenario = FailScenario::setup();
        let (stop_release, stop_gate) = std::sync::mpsc::channel();
        let (stopping_tx, stopping) = std::sync::mpsc::channel();
        let actor = NativeSlowStop(stop_gate, stopping_tx).spawn();
        let caller: SharedReceiver = Arc::default();
        let answered = Arc::new(AtomicUsize::new(0));
        let (started_tx, started) = std::sync::mpsc::channel();
        let (scheduled_tx, scheduled) = std::sync::mpsc::channel();
        let probe = Probe {
            caller: caller.clone(),
            answered: answered.clone(),
            started: started_tx,
        };
        actor.request(ScheduleProbe(probe, scheduled_tx)).unwrap();
        scheduled.recv_timeout(LIMIT).unwrap();
        let (release, gate) = std::sync::mpsc::channel();
        let (entered_tx, entered) = std::sync::mpsc::channel();
        actor.send(Gate(gate, entered_tx)).unwrap();
        entered.recv_timeout(LIMIT).unwrap();
        *caller.lock().unwrap() = Some(
            actor
                .send_request(Answer, spawned_concurrency::Deadline::Never)
                .unwrap(),
        );
        failpoints::configure("job.emit_due", FailPoint::new(Action::Off)).unwrap();
        actor.context().stop();
        release.send(()).unwrap();
        stopping.recv_timeout(LIMIT).unwrap();
        wait_hits("job.emit_due");
        let _ = started.recv_timeout(Duration::from_millis(500));
        stop_release.send(()).unwrap();
        actor.join();
        assert_eq!(
            answered.load(Ordering::SeqCst),
            1,
            "a scheduled emit's payload was destroyed before every caller was answered"
        );
    }
}

/// Counts its `started()` calls.
struct CountsStart(Arc<AtomicUsize>);
impl Actor for CountsStart {
    async fn started(&mut self, _: &Context<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Codex review of 0.9, item 9: the supervisor's admission closes (its
/// start is cancelled) between a generation's admission check and its
/// commit (`start.before_reserved_commit`). The commit holds the gate and
/// refuses: the name never appears (`system.dispatch_actor` would keep a
/// wrongful one visible) and `started()` never runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_after_admission_closed_registers_nothing() {
    use spawned_concurrency::tasks::{Name, StartOptions};
    static NAME: Name<CountsStart> = Name::new("failpoints-closed-commit");
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "start.before_reserved_commit",
        FailPoint::new(Action::Delay(Duration::from_millis(1000))).times(1),
    )
    .unwrap();
    failpoints::configure(
        "system.dispatch_actor",
        FailPoint::new(Action::Delay(Duration::from_millis(1500))).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("failpoints-closed-commit", 1).unwrap();
    let started = Arc::new(AtomicUsize::new(0));
    let counter = started.clone();
    let mut tree = system.supervisor(config(0)).unwrap();
    tree.add(
        ChildSpec::new("late", &group, move |_| {
            let counter = counter.clone();
            async move { Ok::<_, String>(CountsStart(counter)) }
        })
        .options(StartOptions::new().name(NAME.clone())),
    )
    .unwrap();
    // Cancelling the start, once the generation waits in the failpoint,
    // closes admission and rolls the tree back.
    let reached = async {
        while failpoints::stats("start.before_reserved_commit").fired < 1 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::select! {
        _ = tree.start() => panic!("the start finished inside the failpoint"),
        _ = tokio::time::timeout(LIMIT, reached) => {}
    }
    assert_eq!(failpoints::stats("start.before_reserved_commit").fired, 1);
    let until = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < until {
        assert!(
            NAME.whereis().is_none(),
            "registered after admission closed"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(started.load(Ordering::SeqCst), 0, "started() ran");
    assert!(failpoints::stats("start.before_reserved_commit").fired >= 1);
    assert!(system.shutdown(LIMIT).await.complete);
}

/// Starts a linked child from a turn.
struct OwnerNode;
impl Actor for OwnerNode {}
struct LinkChild;
impl Message for LinkChild {
    type Result = ActorRef<OwnerNode>;
}
impl Handler<LinkChild> for OwnerNode {
    async fn handle(
        &mut self,
        _: LinkChild,
        reply: spawned_concurrency::PendingReply<'_, ActorRef<OwnerNode>>,
        ctx: &Context<Self>,
    ) {
        reply.reply(OwnerNode.start_link(ctx).await.unwrap());
    }
}

/// Codex review of 0.9, item 6: an abnormal parent exit skips the S8 polite
/// stop of a linked member, whose link notice carries the reason. If the
/// member unlinks between that decision and the fenced delivery
/// (`scope.before_owner_notices`), the notice is dropped; the member must
/// still be stopped (`Shutdown`), not left running until the scope
/// deadline's kill.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_unlinking_from_an_abnormal_exit_is_still_stopped() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "scope.before_owner_notices",
        FailPoint::new(Action::Delay(Duration::from_millis(1500))).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("failpoints-unlink-race", 2).unwrap();
    let parent = OwnerNode.with_options(&group).start().await.unwrap();
    let child = parent.request(LinkChild).await.unwrap();

    let began = Instant::now();
    parent
        .child_handle()
        .stop_with_reason(ExitReason::shutdown_with("drained"));
    while failpoints::stats("scope.before_owner_notices").fired < 1 {
        assert!(
            began.elapsed() < LIMIT,
            "the publication never reached the window"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    child.context().unlink(&parent.child_handle());
    let reason = tokio::time::timeout(LIMIT, child.child_handle().wait_exit_async())
        .await
        .expect("the member was not stopped");
    assert_eq!(reason, ExitReason::Shutdown(None));
    assert!(
        began.elapsed() < Duration::from_secs(4),
        "stopped only by the deadline: {:?}",
        began.elapsed()
    );
    assert!(system.shutdown(LIMIT).await.complete);
}

/// Codex review of #335, blocker 1: the init expiry has passed when the
/// instance first runs (`system.dispatch_actor` delays it), while the timer
/// task is delayed further (`start.init_timer_fire`). The instance takes the
/// timer's commitment itself: `started()` is never begun and the start
/// answers `InitTimeout`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_start_never_begins_started() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "system.dispatch_actor",
        FailPoint::new(Action::Delay(Duration::from_millis(400))).times(1),
    )
    .unwrap();
    failpoints::configure(
        "start.init_timer_fire",
        FailPoint::new(Action::Delay(Duration::from_millis(2000))).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("failpoints-expired", 1).unwrap();
    let began = Arc::new(AtomicUsize::new(0));
    let started = CountsStart(began.clone())
        .with_options(
            spawned_concurrency::tasks::StartOptions::new()
                .group(&group)
                .init_timeout(Duration::from_millis(50)),
        )
        .start()
        .await;
    assert!(
        matches!(
            started,
            Err(spawned_concurrency::StartError::InitTimeout { .. })
        ),
        "{:?}",
        started.map(|a| a.id())
    );
    assert_eq!(
        began.load(Ordering::SeqCst),
        0,
        "started() ran after expiry"
    );
    assert_eq!(failpoints::stats("system.dispatch_actor").fired, 1);
    assert!(system.shutdown(LIMIT).await.complete);
}

/// A child whose `started()` takes exactly its duration.
struct TakesExactly(Duration);
impl Actor for TakesExactly {
    async fn started(&mut self, _: &Context<Self>) {
        tokio::time::sleep(self.0).await;
    }
}

/// Planted bug 55 (the decision ignores a passed expiry); Codex review of
/// 0.9, item 7 (absolute deadline). The timer task is delayed past the
/// moment `started()` returns (`start.init_timer_fire`), as a blocked
/// runtime would delay it. The expiry is an instant, not the task's
/// arrival: the decision after it is the timer's (`InitTimeout`), and the
/// late task then finds the cell committed and does nothing. (Moved from
/// `start_races.rs`: the site is process-global, and other tests there arm
/// init timers.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delayed_timer_task_does_not_extend_the_deadline() {
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "start.init_timer_fire",
        FailPoint::new(Action::Delay(Duration::from_millis(400))).times(1),
    )
    .unwrap();
    let started = TakesExactly(Duration::from_millis(100))
        .with_options(
            spawned_concurrency::tasks::StartOptions::new().init_timeout(Duration::from_millis(20)),
        )
        .start()
        .await;
    assert!(
        matches!(
            started,
            Err(spawned_concurrency::StartError::InitTimeout { .. })
        ),
        "a start that returned after its deadline became ready: {:?}",
        started.map(|a| a.id())
    );
    assert_eq!(
        failpoints::stats("start.init_timer_fire").fired,
        1,
        "the timer task was not delayed"
    );
}
