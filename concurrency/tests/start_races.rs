//! Targeted start races (unified start design 16.3): each pins one
//! interleaving of the startup decision with an outside event, by explicit
//! waits (gates the actors open and close) or a failpoint, never by timing.
//! `sim_test`s also run under the simulator (`--cfg spawned_sim`), where the
//! schedule explorer varies the remaining interleavings.
#![cfg(feature = "async")]
#![cfg_attr(spawned_sim, allow(unused_imports, dead_code))]

use spawned_concurrency::{
    message::Message,
    system::ActorSystem,
    tasks::{Actor, ActorStart, Context, Handler, StartOptions},
    ExitReason, PendingReply, StartError,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

const LIMIT: Duration = Duration::from_secs(10);

struct Ping;
impl Message for Ping {
    type Result = ();
}

/// A child whose `started()` reports that it began, then waits on a gate.
struct Gated {
    entered: Option<oneshot::Sender<()>>,
    gate: Option<oneshot::Receiver<()>>,
    trap: bool,
    started: Arc<AtomicUsize>,
}

impl Gated {
    fn new(trap: bool) -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered) = oneshot::channel();
        let (release, gate) = oneshot::channel();
        let child = Self {
            entered: Some(entered_tx),
            gate: Some(gate),
            trap,
            started: Arc::default(),
        };
        (child, entered, release)
    }
}

impl Actor for Gated {
    async fn started(&mut self, ctx: &Context<Self>) {
        self.started.fetch_add(1, Ordering::SeqCst);
        if self.trap {
            ctx.trap_exit(true);
        }
        if let Some(entered) = self.entered.take() {
            let _ = entered.send(());
        }
        if let Some(gate) = self.gate.take() {
            let _ = gate.await;
        }
    }
}

impl Handler<Ping> for Gated {
    async fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        reply.reply(());
    }
}

/// Planted bug 33: a kill outranks a held untrapped signal (design 2.3
/// rows 2 and 3): a non-trapping child that gets an exit signal and then a
/// kill while `started()` runs fails its start `Killed`.
#[spawned_macros::sim_test]
async fn kill_outranks_a_held_signal_during_started() {
    let (child, entered, release) = Gated::new(false);
    let starting = child.start();
    let handle = starting.actor_ref().unwrap().child_handle();
    entered.await.unwrap();
    handle.exit(ExitReason::Shutdown(None));
    handle.kill();
    release.send(()).unwrap();
    let result = starting.await;
    assert!(
        matches!(
            result,
            Err(StartError::InitExited {
                reason: ExitReason::Killed,
                pending: None
            })
        ),
        "{result:?}"
    );
    assert_eq!(handle.wait_exit_async().await, ExitReason::Killed);
}

/// A parent that begins its own exit, then tries a `start_link` in the same
/// turn.
struct StopsThenLinks {
    child_started: Arc<AtomicUsize>,
}
impl Actor for StopsThenLinks {}

struct StopThenLink;
impl Message for StopThenLink {
    type Result = Result<(), StartError>;
}
impl Handler<StopThenLink> for StopsThenLinks {
    async fn handle(
        &mut self,
        _: StopThenLink,
        reply: PendingReply<'_, Result<(), StartError>>,
        ctx: &Context<Self>,
    ) {
        ctx.stop();
        let (mut child, _entered, _release) = Gated::new(false);
        child.started = self.child_started.clone();
        reply.reply(child.start_link(ctx).await.map(|_| ()));
    }
}

/// Planted bug 32: a parent whose exit has begun (its own `ctx.stop()`,
/// still in its turn: requested, not dead) refuses `start_link` at stage 1
/// (`ParentExited`); no child runs.
#[spawned_macros::sim_test]
async fn start_link_through_an_exiting_parent_is_refused() {
    let child_started = Arc::new(AtomicUsize::new(0));
    let parent = StopsThenLinks {
        child_started: child_started.clone(),
    }
    .start()
    .await
    .unwrap();
    let result = parent.request(StopThenLink).await.unwrap();
    assert!(
        matches!(result, Err(StartError::ParentExited)),
        "{result:?}"
    );
    parent.wait_exit().await;
    assert_eq!(child_started.load(Ordering::SeqCst), 0);
}

/// A root whose `stopped()` reports and then waits on a gate.
struct SlowStop {
    entered: Mutex<Option<oneshot::Sender<()>>>,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
}
impl Actor for SlowStop {
    async fn started(&mut self, ctx: &Context<Self>) {
        // Trapping: the system's Shutdown runs stopped() (E3).
        ctx.trap_exit(true);
    }
    async fn stopped(&mut self, _: &Context<Self>) {
        let entered = self.entered.lock().unwrap().take();
        if let Some(entered) = entered {
            let _ = entered.send(());
        }
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
    }
}

/// Planted bug 34: row 9. The group's admission closes (system shutdown
/// began) while a managed child is in `started()` and before its own
/// Shutdown reaches it (the system stops roots newest first; a newer root's
/// slow `stopped()` holds the coordinator): the child's ready return
/// commits nothing and its start fails `Shutdown`.
#[spawned_macros::sim_test]
async fn ready_after_the_group_closed_fails_the_start() {
    let system = Arc::new(ActorSystem::new().unwrap());
    let group = system.async_group("start-races-closing", 4).unwrap();
    let (child, child_entered, release_child) = Gated::new(true);
    let starting = child.with_options(&group).start();
    child_entered.await.unwrap();
    let (stop_entered_tx, stop_entered) = oneshot::channel();
    let (release_stop, stop_gate) = oneshot::channel();
    let newer = SlowStop {
        entered: Mutex::new(Some(stop_entered_tx)),
        gate: Mutex::new(Some(stop_gate)),
    }
    .with_options(&group)
    .start()
    .await
    .unwrap();
    let shutdown = {
        let system = system.clone();
        spawned_rt::tasks::spawn(async move { system.shutdown(LIMIT).await.complete })
    };
    // The newer root is in stopped(): admission is closed, the child is not
    // signalled yet.
    stop_entered.await.unwrap();
    release_child.send(()).unwrap();
    let result = starting.await;
    assert!(
        matches!(
            result,
            Err(StartError::InitExited {
                reason: ExitReason::Shutdown(None),
                pending: None
            })
        ),
        "{result:?}"
    );
    release_stop.send(()).unwrap();
    newer.wait_exit().await;
    assert!(shutdown.await.unwrap());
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

/// Planted bug 25 (simulator race): `started()` returns shortly before the
/// init timer's instant (at the instant itself the decision is now always
/// the timer's), and the timer then runs. A child answered `Started` is
/// never killed by the timer (`TimeoutNeverKillsReady`). Under the
/// simulator the start is always ready; on a loaded real runtime it may
/// time out, which is also correct.
#[spawned_macros::sim_test]
async fn the_init_timer_never_kills_a_ready_child() {
    let after = Duration::from_millis(50);
    let result = TakesExactly(after / 2)
        .with_options(StartOptions::new().init_timeout(after))
        .start()
        .await;
    #[cfg(spawned_sim)]
    assert!(
        result.is_ok(),
        "ready before the expiry: {:?}",
        result.as_ref().err()
    );
    match result {
        Ok(actor) => {
            // Past the expiry: the timer has run and lost.
            spawned_rt::tasks::sleep(after).await;
            assert!(
                actor.request(Ping).await.is_ok(),
                "a child answered Started was killed by the init timer"
            );
            actor.child_handle().stop();
            actor.wait_exit().await;
        }
        Err(StartError::InitTimeout { .. }) => {}
        other => panic!("{other:?}"),
    }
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

/// S8 (`OwnerRefusalOnlyOnShutdown`, `PPublish`): a managed parent that
/// exits `Normal` while its owned linked child is still in `started()`
/// refuses nothing through its scope; the child gets the `Shutdown` its
/// scope sends at the parent's publication, held until `started()` returns
/// (design 2.3). A trapping child commits ready (`Started`) and then ends
/// `Shutdown` through `stopped()`; a non-trapping one fails its start with
/// it, as an OTP process in `init/1` dies of an untrapped parent exit.
#[spawned_macros::sim_test]
async fn an_owned_child_in_started_gets_shutdown_after_init() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("start-races-owned", 4).unwrap();
    for trap in [true, false] {
        let parent = TakesExactly(Duration::ZERO)
            .with_options(&group)
            .start()
            .await
            .unwrap();
        let (child, entered, release) = Gated::new(trap);
        let starting = child.start_link(&parent.context());
        let handle = starting.actor_ref().unwrap().child_handle();
        entered.await.unwrap();
        parent.child_handle().stop();
        assert_eq!(parent.wait_exit().await, ExitReason::Normal);
        release.send(()).unwrap();
        let result = starting.await;
        if trap {
            assert!(result.is_ok(), "{result:?}");
        } else {
            assert!(
                matches!(
                    result,
                    Err(StartError::InitExited {
                        reason: ExitReason::Shutdown(None),
                        ..
                    })
                ),
                "{result:?}"
            );
        }
        assert_eq!(handle.wait_exit_async().await, ExitReason::Shutdown(None));
    }
    assert!(system.shutdown(LIMIT).await.complete);
}

/// A managed parent that traps exits and whose `stopped()` waits on a gate.
struct StuckParent {
    gate: Mutex<Option<oneshot::Receiver<()>>>,
}
impl Actor for StuckParent {
    async fn stopped(&mut self, _: &Context<Self>) {
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
    }
}

/// S8 deadlines: the scope deadline is anchored at the parent's exit begin,
/// so a parent stuck in `stopped()` (never published, so its members get no
/// polite `Shutdown`) delays nothing: at its `shutdown_timeout` (5 s) its
/// owned member is killed.
#[spawned_macros::sim_test]
async fn a_parent_stuck_in_stopped_does_not_delay_the_scope_deadline() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("start-races-stuck", 4).unwrap();
    let (release, gate) = oneshot::channel();
    let parent = StuckParent {
        gate: Mutex::new(Some(gate)),
    }
    .with_options(&group)
    .start()
    .await
    .unwrap();
    let child = TakesExactly(Duration::ZERO)
        .start_link(&parent.context())
        .await
        .unwrap();
    let began = spawned_rt::time::Instant::now();
    parent.child_handle().stop();
    assert_eq!(child.wait_exit().await, ExitReason::Killed);
    assert!(
        began.elapsed() >= Duration::from_secs(5),
        "killed before the deadline"
    );
    assert!(parent.child_handle().is_alive(), "the parent was not stuck");
    release.send(()).unwrap();
    parent.wait_exit().await;
    assert!(system.shutdown(LIMIT).await.complete);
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
