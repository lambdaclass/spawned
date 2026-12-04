//! Supervised starts (unified start, section 9): `ChildSpec::options`, the
//! typed `ChildStartError`, and the attempt's one absolute deadline (the
//! factory, the commit's recheck, then the instance's init timer).
#![cfg(all(feature = "async", not(spawned_sim)))]
use spawned_concurrency::{
    message::Message,
    supervision::{ChildSpec, ChildStartError, SupervisorConfig, SupervisorError},
    system::ActorSystem,
    tasks::{Actor, Context, Handler, Init, Name, StartOptions},
    StartError,
};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
enum Start {
    Ready,
    Fail,
    /// `started()` sleeps this long (it is never interrupted).
    Slow(Duration),
}

struct Child {
    start: Start,
    started: Arc<AtomicUsize>,
}
impl Child {
    fn new(start: Start) -> Self {
        Self {
            start,
            started: Arc::default(),
        }
    }
}
impl Actor for Child {
    async fn started(&mut self, _: &Context<Self>) -> Init<Self> {
        self.started.fetch_add(1, Ordering::SeqCst);
        match self.start {
            Start::Ready => Init::ready(),
            Start::Fail => Init::error("no config"),
            Start::Slow(delay) => {
                tokio::time::sleep(delay).await;
                Init::ready()
            }
        }
    }
}

struct Crash;
impl Message for Crash {
    type Result = ();
}
impl Handler<Crash> for Child {
    async fn handle(
        &mut self,
        _: Crash,
        _: spawned_concurrency::PendingReply<'_, ()>,
        _: &Context<Self>,
    ) {
        panic!("injected child failure");
    }
}

/// The first start's cause, which must fail.
async fn first_start_cause(
    system: &ActorSystem,
    spec: ChildSpec<Child>,
) -> (ChildStartError, Duration) {
    let mut tree = system.supervisor(SupervisorConfig::default()).unwrap();
    tree.add(spec).unwrap();
    let began = Instant::now();
    match tokio::time::timeout(4 * LIMIT, tree.start()).await.unwrap() {
        Err(SupervisorError::FailedToStartChild { cause, .. }) => (*cause, began.elapsed()),
        Err(other) => panic!("unexpected {other:?}"),
        Ok(_) => panic!("the first start must fail"),
    }
}

/// Every generation registers the spec's name with its start, and releases
/// it at its death: after a restart the name resolves to the replacement.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn options_name_follows_each_generation() {
    static NAME: Name<Child> = Name::new("supervised-start-name");
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("supervised-name", 1).unwrap();
    let mut tree = system.supervisor(SupervisorConfig::default()).unwrap();
    let child = tree
        .add(
            ChildSpec::new("named", &group, |_| async {
                Ok::<_, String>(Child::new(Start::Ready))
            })
            .options(StartOptions::new().name(NAME.clone()).label("rpc")),
        )
        .unwrap();
    let supervisor = tree.start().await.unwrap();
    let first = child.current().unwrap();
    assert_eq!(NAME.whereis().map(|a| a.id()), Some(first.id()));
    let info = group
        .actors()
        .into_iter()
        .find(|info| info.id == first.id())
        .unwrap();
    assert_eq!(info.label.as_deref(), Some("rpc"));
    let _ = first.send(Crash);
    let second = tokio::time::timeout(LIMIT, child.wait_for_generation(1))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(second.id(), first.id());
    assert_eq!(NAME.whereis().map(|a| a.id()), Some(second.id()));
    assert!(supervisor.shutdown(LIMIT).await.complete);
    assert!(NAME.whereis().is_none());
    assert!(system.shutdown(LIMIT).await.complete);
}

/// A group in the options replaces the positional one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn options_group_replaces_the_positional_group() {
    let system = ActorSystem::new().unwrap();
    let positional = system.async_group("supervised-positional", 1).unwrap();
    let chosen = system.async_group("supervised-chosen", 1).unwrap();
    let mut tree = system.supervisor(SupervisorConfig::default()).unwrap();
    let child = tree
        .add(
            ChildSpec::new("placed", &positional, |_| async {
                Ok::<_, String>(Child::new(Start::Ready))
            })
            .options(StartOptions::new().group(&chosen)),
        )
        .unwrap();
    let supervisor = tree.start().await.unwrap();
    let id = child.current().unwrap().id();
    assert!(chosen.actors().iter().any(|info| info.id == id));
    assert!(!positional.actors().iter().any(|info| info.id == id));
    assert!(supervisor.shutdown(LIMIT).await.complete);
    assert!(system.shutdown(LIMIT).await.complete);
}

/// A supervised child is always managed: a backend, or an option invalid
/// in the group, is refused by `add()`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_options_are_refused_at_add() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("supervised-invalid", 1).unwrap();
    let mut tree = system.supervisor(SupervisorConfig::default()).unwrap();
    let factory = |_| async { Ok::<_, String>(Child::new(Start::Ready)) };
    for options in [
        StartOptions::new().backend(spawned_concurrency::tasks::Backend::Thread),
        StartOptions::new().stack_size(1 << 20),
        StartOptions::new().init_timeout(Duration::ZERO),
    ] {
        let refused = tree.add(ChildSpec::new("invalid", &group, factory).options(options));
        assert!(
            matches!(refused, Err(SupervisorError::Configuration(_))),
            "{:?}",
            refused.err()
        );
    }
    assert!(system.shutdown(LIMIT).await.complete);
}

/// The factory's error is `Factory`; `started()`'s is `Start(InitFailed)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn causes_are_typed() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("supervised-causes", 1).unwrap();
    let (cause, _) = first_start_cause(
        &system,
        ChildSpec::new("factory", &group, |_| async {
            Err::<Child, _>("no backend")
        }),
    )
    .await;
    assert!(
        matches!(&cause, ChildStartError::Factory(e) if e == "no backend"),
        "{cause:?}"
    );
    let (cause, _) = first_start_cause(
        &system,
        ChildSpec::new("init", &group, |_| async {
            Ok::<_, String>(Child::new(Start::Fail))
        }),
    )
    .await;
    assert!(
        matches!(&cause, ChildStartError::Start(StartError::InitFailed { cause, pending: None }) if cause == "no config"),
        "{cause:?}"
    );
    assert!(system.shutdown(LIMIT).await.complete);
}

/// The deadline expires in the factory: `StartupTimeout { pending: None }`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deadline_in_the_factory_is_a_startup_timeout() {
    let system = ActorSystem::new().unwrap();
    let group = system
        .async_group("supervised-factory-deadline", 1)
        .unwrap();
    let (cause, elapsed) = first_start_cause(
        &system,
        ChildSpec::new("slow-factory", &group, |_| async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok::<_, String>(Child::new(Start::Ready))
        })
        .startup_timeout(Duration::from_millis(200)),
    )
    .await;
    assert!(
        matches!(cause, ChildStartError::StartupTimeout { pending: None }),
        "{cause:?}"
    );
    assert!(elapsed < LIMIT, "{elapsed:?}");
    assert!(system.shutdown(LIMIT).await.complete);
}

/// A factory that returns after the deadline: the commit rechecks it and
/// refuses, so no instance is ever created (`started()` never runs).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_commit_refuses_after_the_deadline() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("supervised-commit-deadline", 1).unwrap();
    let started = Arc::new(AtomicUsize::new(0));
    let counter = started.clone();
    let (cause, _) = first_start_cause(
        &system,
        ChildSpec::new("blocking-factory", &group, move |_| {
            let counter = counter.clone();
            async move {
                // Blocks its worker past the deadline, so the attempt's
                // timer cannot preempt the factory: only the commit's
                // recheck stops the instance.
                std::thread::sleep(Duration::from_millis(400));
                let mut child = Child::new(Start::Ready);
                child.started = counter;
                Ok::<_, String>(child)
            }
        })
        .startup_timeout(Duration::from_millis(100)),
    )
    .await;
    assert!(
        matches!(cause, ChildStartError::StartupTimeout { pending: None }),
        "{cause:?}"
    );
    assert_eq!(started.load(Ordering::SeqCst), 0, "an instance was created");
    assert!(system.shutdown(LIMIT).await.complete);
}

/// After the commit the init timer fires at the earlier of the deadline and
/// `options.init_timeout`: `Start(InitTimeout)`, long before the deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_earlier_init_timeout_wins_over_the_deadline() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("supervised-init-timeout", 1).unwrap();
    let (cause, elapsed) = first_start_cause(
        &system,
        ChildSpec::new("slow-init", &group, |_| async {
            Ok::<_, String>(Child::new(Start::Slow(Duration::from_millis(600))))
        })
        .startup_timeout(Duration::from_secs(60))
        .options(StartOptions::new().init_timeout(Duration::from_millis(100))),
    )
    .await;
    assert!(
        matches!(
            cause,
            ChildStartError::Start(StartError::InitTimeout { .. })
        ),
        "{cause:?}"
    );
    assert!(elapsed < LIMIT, "{elapsed:?}");
    assert!(system.shutdown(LIMIT).await.complete);
}

/// Without `init_timeout`, the attempt's deadline arms the init timer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_deadline_arms_the_init_timer() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("supervised-deadline-timer", 1).unwrap();
    let (cause, elapsed) = first_start_cause(
        &system,
        ChildSpec::new("slow-init", &group, |_| async {
            Ok::<_, String>(Child::new(Start::Slow(Duration::from_millis(600))))
        })
        .startup_timeout(Duration::from_millis(100)),
    )
    .await;
    assert!(
        matches!(
            cause,
            ChildStartError::Start(StartError::InitTimeout { .. })
        ),
        "{cause:?}"
    );
    assert!(elapsed < LIMIT, "{elapsed:?}");
    assert!(system.shutdown(LIMIT).await.complete);
}

/// `started()` blocks its thread past the deadline.
struct Blocks(Duration);
impl Actor for Blocks {
    async fn started(&mut self, _: &Context<Self>) {
        std::thread::sleep(self.0);
    }
}

/// The init deadline is absolute (Codex review of 0.9, item 7): on a
/// current-thread runtime a `started()` that blocks past it starves the
/// timer task, and must still commit `InitTimeout`, never ready.
#[tokio::test(flavor = "current_thread")]
async fn a_started_blocking_past_init_timeout_times_out() {
    use spawned_concurrency::tasks::ActorStart;
    let started = Blocks(Duration::from_millis(300))
        .with_options(StartOptions::new().init_timeout(Duration::from_millis(50)))
        .start()
        .await;
    assert!(
        matches!(started, Err(StartError::InitTimeout { .. })),
        "{:?}",
        started.map(|a| a.id())
    );
}

/// The same for a supervised attempt's deadline: the generation must not
/// become ready after its `startup_timeout`.
#[tokio::test(flavor = "current_thread")]
async fn a_supervised_started_blocking_past_the_deadline_times_out() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("supervised-blocking", 1).unwrap();
    let mut tree = system.supervisor(SupervisorConfig::default()).unwrap();
    tree.add(
        ChildSpec::new("blocks", &group, |_| async {
            Ok::<_, String>(Blocks(Duration::from_millis(300)))
        })
        .startup_timeout(Duration::from_millis(50)),
    )
    .unwrap();
    match tokio::time::timeout(4 * LIMIT, tree.start()).await.unwrap() {
        Err(SupervisorError::FailedToStartChild { cause, .. }) => assert!(
            matches!(
                *cause,
                ChildStartError::Start(StartError::InitTimeout { .. })
            ),
            "{cause:?}"
        ),
        Err(other) => panic!("unexpected {other:?}"),
        Ok(_) => panic!("a generation became ready after its deadline"),
    }
    assert!(system.shutdown(LIMIT).await.complete);
}

/// Codex review of 0.9, item 9: the supervisor's admission closes (its
/// start is cancelled) between a generation's admission check and its
/// commit. The commit holds the gate and refuses: the name never appears
/// and `started()` never runs.
#[cfg(feature = "failpoints")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_after_admission_closed_registers_nothing() {
    use spawned_concurrency::failpoints::{self, Action, FailPoint, FailScenario};
    static NAME: Name<Child> = Name::new("supervised-start-closed");
    let _scenario = FailScenario::setup();
    failpoints::configure(
        "start.before_reserved_commit",
        FailPoint::new(Action::Delay(Duration::from_millis(300))).times(1),
    )
    .unwrap();
    // A wrongful commit stays visible: its dispatch is held back.
    failpoints::configure(
        "system.dispatch_actor",
        FailPoint::new(Action::Delay(Duration::from_millis(400))).times(1),
    )
    .unwrap();
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("supervised-closed", 1).unwrap();
    let started = Arc::new(AtomicUsize::new(0));
    let counter = started.clone();
    let mut tree = system.supervisor(SupervisorConfig::default()).unwrap();
    tree.add(
        ChildSpec::new("late", &group, move |_| {
            let mut child = Child::new(Start::Ready);
            child.started = counter.clone();
            async move { Ok::<_, String>(child) }
        })
        .options(StartOptions::new().name(NAME.clone())),
    )
    .unwrap();
    // Cancelling the start closes admission and rolls the tree back while
    // the generation waits in the failpoint.
    assert!(
        tokio::time::timeout(Duration::from_millis(100), tree.start())
            .await
            .is_err()
    );
    let until = std::time::Instant::now() + Duration::from_millis(800);
    while std::time::Instant::now() < until {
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
