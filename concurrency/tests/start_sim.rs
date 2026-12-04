//! Simulator races of the unified start (docs/design/unified-start.md 16.3):
//! every race of the 16.1 matrix's Sim column that the simulator can
//! interleave, each run under PCT at depths 1, 2 and 3 and under bounded
//! DFS (`race!` below). A failure prints its seed, the PCT parameters and a
//! decision tape that replays it (docs/TESTING.md, "Seeds and decision
//! tapes"). In a normal build each body runs once on Tokio.
//!
//! The simulator runs one task per poll and never preempts a poll, so a
//! race exists here only between two polls. The child's death point D, the
//! destruction of its state, the release of its name and slot and its
//! publication run in one poll of its task (`run_actor` to
//! `ActorCleanup::drop`), as do a non-ready startup decision and D. The two
//! 16.1 races that live inside that poll, `retry_never_overlaps_old_drop`
//! and `kill_races_d_after_failed_init`, are therefore not here: they need
//! real threads (`start_races.rs`, and the unit test
//! `link::tests::reason_precedence_until_death`).
//!
//! Each race names the model properties it checks (`Start.tla`) and the
//! planted bug that makes it fail (`verification/planted/patches/`).
//!
//! ```sh
//! cargo sim-test -p spawned-concurrency --test start_sim
//! cargo sim-test -p spawned-concurrency --test start_sim name_registration_race
//! ```
#![cfg(feature = "async")]

#[macro_use]
#[path = "support/deadline.rs"]
mod deadline;

use spawned_concurrency::{
    message::Message,
    system::ActorSystem,
    tasks::{Actor, ActorRef, ActorStart, Context, Handler, Init, Name, StartOptions},
    ActorId, ChildHandle, Down, Exit, ExitReason, PendingReply, StartError,
};
use spawned_rt::tasks::{oneshot, sleep, spawn, yield_now};
use std::future::IntoFuture;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Each race as four tests: PCT at depths 1-3 and DFS with two delays
/// (150 and 300 runs unless given).
macro_rules! race {
    ($name:ident) => {
        race!($name, 150, 300);
    };
    ($name:ident, $pct:literal, $dfs:literal) => {
        mod $name {
            #[spawned_macros::sim_test(explore = "pct:d=1", iterations = $pct)]
            async fn pct_d1() {
                super::$name().await
            }
            #[spawned_macros::sim_test(explore = "pct:d=2", iterations = $pct)]
            async fn pct_d2() {
                super::$name().await
            }
            #[spawned_macros::sim_test(explore = "pct:d=3", iterations = $pct)]
            async fn pct_d3() {
                super::$name().await
            }
            #[spawned_macros::sim_test(explore = "dfs:bound=2", iterations = $dfs)]
            async fn dfs() {
                super::$name().await
            }
        }
    };
}

const LIMIT: Duration = Duration::from_secs(10);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

async fn yields(n: usize) {
    for _ in 0..n {
        yield_now().await;
    }
}

type Log = Arc<Mutex<Vec<String>>>;
type Holders = Arc<Mutex<Vec<ChildHandle>>>;

/// Whether `id` is one of the committed instances.
fn committed(holders: &Holders, id: spawned_concurrency::ActorId) -> bool {
    let holders = holders.lock().unwrap_or_else(|p| p.into_inner());
    holders.iter().any(|h| h.id() == id)
}

/// Record a new holder of a name after checking that every earlier one is
/// published (`NameUnique`: one holder at a time).
fn take_over(holders: &Holders, me: ChildHandle) {
    let mut holders = holders.lock().unwrap_or_else(|p| p.into_inner());
    let live: Vec<_> = holders
        .iter()
        .filter(|h| h.exit_reason().is_none())
        .map(|h| h.id())
        .collect();
    holders.push(me.clone());
    drop(holders);
    assert!(
        live.is_empty(),
        "two holders of one name: {} committed while {live:?} unpublished",
        me.id()
    );
}

fn push(log: &Log, entry: impl Into<String>) {
    log.lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(entry.into());
}

fn entries(log: &Log) -> Vec<String> {
    log.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

fn count(log: &Log, prefix: &str) -> usize {
    entries(log)
        .iter()
        .filter(|e| e.starts_with(prefix))
        .count()
}

fn notices(log: &Log, prefix: &str) -> Vec<String> {
    entries(log)
        .into_iter()
        .filter(|e| e.starts_with(prefix))
        .collect()
}

/// A registry name of this test: the tests of one binary run in parallel
/// and share the process-global registry. The simulator runs each body on a
/// thread named after the test.
fn unique_name(tag: &str) -> Name<Kid> {
    let thread = std::thread::current();
    Name::from_string(format!(
        "start-sim-{tag}-{}",
        thread.name().unwrap_or("main")
    ))
}

struct Ping;
impl Message for Ping {
    type Result = ();
}
struct Cont;
impl Message for Cont {
    type Result = ();
}
struct Boom;
impl Message for Boom {
    type Result = ();
}
/// Logged as `work:{sender}:{seq}`.
struct Work(u8, u8);
impl Message for Work {
    type Result = ();
}

/// What a `Kid`'s `started()` returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Then {
    Ready,
    Continue,
    Error,
    Panic,
    Stop,
    /// Ready with a continuation that panics: a crash right after readiness.
    PanicLater,
}

/// The child of every race. `started()` logs, records its execution group,
/// sets `trap_exit` if asked, reports that it began, waits on its gate, then
/// yields and naps before returning `then`.
struct Kid {
    then: Then,
    trap: bool,
    yields: usize,
    nap: Duration,
    entered: Option<oneshot::Sender<()>>,
    gate: Option<oneshot::Receiver<()>>,
    log: Log,
    group: Arc<Mutex<Option<Option<String>>>>,
    /// The parent whose edge `started()` checks, and what it saw: the
    /// child's links and the parent's monitors when `started()` began.
    probe: Option<(ChildHandle, Edges)>,
}

/// The edges a `Kid` saw at the start of `started()`: its own links and its
/// parent's monitors.
type Edges = Arc<Mutex<Option<(Vec<ActorId>, Vec<ActorId>)>>>;

impl Kid {
    fn new(then: Then) -> Self {
        Self {
            then,
            trap: false,
            yields: 0,
            nap: Duration::ZERO,
            entered: None,
            gate: None,
            log: Log::default(),
            group: Arc::default(),
            probe: None,
        }
    }
    /// Record the edges to `parent` when `started()` begins.
    fn probe(mut self, parent: &ChildHandle) -> (Self, Edges) {
        let edges = Edges::default();
        self.probe = Some((parent.clone(), edges.clone()));
        (self, edges)
    }
    fn trap(mut self) -> Self {
        self.trap = true;
        self
    }
    fn yields(mut self, n: usize) -> Self {
        self.yields = n;
        self
    }
    fn nap(mut self, nap: Duration) -> Self {
        self.nap = nap;
        self
    }
    fn log(mut self, log: &Log) -> Self {
        self.log = log.clone();
        self
    }
    /// The kid, the "began `started()`" signal and the gate's release.
    fn gated(mut self) -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered) = oneshot::channel();
        let (release, gate) = oneshot::channel();
        self.entered = Some(entered_tx);
        self.gate = Some(gate);
        (self, entered, release)
    }
}

impl Actor for Kid {
    #[allow(refining_impl_trait)]
    async fn started(&mut self, ctx: &Context<Self>) -> Init<Self> {
        // Before any await: the edges the commit installed.
        if let Some((parent, edges)) = &self.probe {
            let links = ctx.actor_ref().child_handle().links();
            *edges.lock().unwrap_or_else(|p| p.into_inner()) = Some((links, parent.monitors()));
        }
        push(&self.log, "started");
        *self.group.lock().unwrap_or_else(|p| p.into_inner()) =
            Some(ctx.execution_group().and_then(|g| g.name()));
        if self.trap {
            ctx.trap_exit(true);
        }
        if let Some(entered) = self.entered.take() {
            let _ = entered.send(());
        }
        if let Some(gate) = self.gate.take() {
            let _ = gate.await;
        }
        yields(self.yields).await;
        if !self.nap.is_zero() {
            sleep(self.nap).await;
        }
        match self.then {
            Then::Ready => Init::ready(),
            Then::Continue => Init::continue_with(Cont),
            Then::Error => Init::error("no config"),
            Then::Panic => panic!("init panic"),
            Then::Stop => Init::stop(ExitReason::Shutdown(None)),
            Then::PanicLater => Init::continue_with(Boom),
        }
    }
    async fn stopped(&mut self, _: &Context<Self>) {
        push(&self.log, "stopped");
    }
    async fn exit_received(&mut self, exit: Exit, _: &Context<Self>) {
        push(&self.log, format!("exit:{:?}", exit.reason));
    }
}

impl Drop for Kid {
    fn drop(&mut self) {
        push(&self.log, "drop");
    }
}

impl Handler<Ping> for Kid {
    async fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        reply.reply(());
    }
}
impl Handler<Cont> for Kid {
    async fn handle(&mut self, _: Cont, _: PendingReply<'_, ()>, _: &Context<Self>) {
        push(&self.log, "continue");
    }
}
impl Handler<Boom> for Kid {
    async fn handle(&mut self, _: Boom, _: PendingReply<'_, ()>, _: &Context<Self>) {
        panic!("crash right after readiness");
    }
}
impl Handler<Work> for Kid {
    async fn handle(&mut self, w: Work, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        push(&self.log, format!("work:{}:{}", w.0, w.1));
        reply.reply(());
    }
}

/// A start's parent: logs the `Exit`s it traps and the `Down`s it gets.
struct Parent {
    trap: bool,
    log: Log,
}

impl Actor for Parent {
    async fn started(&mut self, ctx: &Context<Self>) {
        ctx.trap_exit(self.trap);
    }
    async fn exit_received(&mut self, exit: Exit, _: &Context<Self>) {
        push(&self.log, format!("exit:{:?}", exit.reason));
    }
}
impl Handler<Down> for Parent {
    async fn handle(&mut self, down: Down, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        push(&self.log, format!("down:{:?}", down.reason));
        reply.reply(());
    }
}
impl Handler<Ping> for Parent {
    async fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        reply.reply(());
    }
}

async fn parent(trap: bool) -> (ActorRef<Parent>, Log) {
    let log = Log::default();
    let p = Parent {
        trap,
        log: log.clone(),
    }
    .start()
    .await
    .unwrap();
    (p, log)
}

/// A round trip: everything queued at the parent before it was handled.
async fn settle(p: &ActorRef<Parent>) {
    let _ = p.request(Ping).await;
}

/// A `Down` is enqueued by the monitor's waiter task after publication:
/// wait for one, bounded, then settle again so a second one would show.
async fn downs(p: &ActorRef<Parent>, log: &Log) -> Vec<String> {
    for _ in 0..50 {
        settle(p).await;
        if count(log, "down:") > 0 {
            break;
        }
        sleep(ms(1)).await;
    }
    settle(p).await;
    notices(log, "down:")
}

async fn stop_and_wait<A: Actor>(actor: &ActorRef<A>) -> ExitReason {
    actor.child_handle().stop();
    within!(actor.wait_exit()).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
    /// `start_link` from a trapping parent.
    LinkTrapping,
    /// `start_link` from a non-trapping parent.
    Link,
    /// `start_monitor`.
    Monitor,
}

/// Start `kid` from `p` with `edge`; the child's handle and its wait.
fn start_from(
    kid: Kid,
    options: StartOptions<Kid>,
    p: &ActorRef<Parent>,
    edge: Edge,
) -> (
    ChildHandle,
    spawned_rt::tasks::JoinHandle<Result<(), StartError>>,
) {
    let ctx = p.context();
    match edge {
        Edge::Monitor => {
            let starting = kid.with_options(options).start_monitor(&ctx);
            let child = starting.actor_ref().unwrap().child_handle();
            (child, spawn(async move { starting.await.map(|_| ()) }))
        }
        Edge::Link | Edge::LinkTrapping => {
            let starting = kid.with_options(options).start_link(&ctx);
            let child = starting.actor_ref().unwrap().child_handle();
            (child, spawn(async move { starting.await.map(|_| ()) }))
        }
    }
}

/// The final reason a failed start's answer reports (`InitFailed` and
/// `Ignored` mean `Normal`), or `None` for any other answer.
fn answered_reason(answer: &Result<(), StartError>) -> Option<ExitReason> {
    match answer {
        Err(StartError::InitExited {
            reason,
            pending: None,
        }) => Some(reason.clone()),
        Err(StartError::InitFailed { pending: None, .. })
        | Err(StartError::Ignored { pending: None }) => Some(ExitReason::Normal),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// L8: the commit, and a refusal that is never observable
// ---------------------------------------------------------------------------

/// L8 (`AbortInvisible`, `NameUnique`, `NameHeldUntilReleased`). A named
/// holder in `started()` races three competing starts of its name, one of
/// them first refused by a closed group, and a `whereis` prober. The holder
/// is found while it initialises; a competitor is refused with the live
/// holder as `existing` until the holder's publication, and commits only
/// after it; `whereis` returns only committed, unpublished instances; no
/// refused start runs `started()` or leaves its name. Planted bug 46 (the
/// name registered at the child's first poll instead of the commit) lets a
/// competitor commit beside the initialising holder.
async fn commit_races_whereis_and_competing_admission() {
    let name = unique_name("commit");
    let log = Log::default();
    let holders = Holders::default();
    let (holder, entered, release) = Kid::new(Then::Ready).log(&log).gated();
    let starting = holder
        .with_options(StartOptions::new().name(name.clone()))
        .start();
    let first = starting.actor_ref().expect("the first commit wins");
    take_over(&holders, first.child_handle());
    let first_wait = spawn(async move { starting.await.map(|a| a.id()) });

    let prober = {
        let (name, holders) = (name.clone(), holders.clone());
        spawn(async move {
            for _ in 0..30 {
                if let Some(found) = name.whereis() {
                    assert!(
                        found.child_handle().exit_reason().is_none(),
                        "whereis returned a published instance"
                    );
                    assert!(
                        committed(&holders, found.id()),
                        "whereis returned an instance that never committed"
                    );
                }
                yield_now().await;
            }
        })
    };

    // A group that no longer admits: its refusal must leave no trace.
    let closed = ActorSystem::new().unwrap();
    let closed_group = closed.async_group("start-sim-closed", 1).unwrap();
    assert!(closed.shutdown(LIMIT).await.complete);

    let contenders: Vec<_> = (0..3usize)
        .map(|i| {
            let (name, holders, log) = (name.clone(), holders.clone(), log.clone());
            let closed_group = closed_group.clone();
            spawn(async move {
                if i == 0 {
                    let refused = Kid::new(Then::Ready)
                        .log(&log)
                        .with_options(StartOptions::new().group(&closed_group).name(name.clone()))
                        .start();
                    assert!(
                        matches!(refused.actor_ref(), Err(StartError::Closed)),
                        "{:?}",
                        refused.actor_ref().err()
                    );
                }
                yields(i * 2).await;
                let starting = Kid::new(Then::Ready)
                    .log(&log)
                    .with_options(StartOptions::new().name(name.clone()))
                    .start();
                match starting.actor_ref().err().cloned() {
                    Some(StartError::AlreadyStarted {
                        existing: Some(existing),
                        ..
                    }) => {
                        assert!(
                            existing.exit_reason().is_none(),
                            "refused by a holder already published"
                        );
                        assert!(
                            committed(&holders, existing.id()),
                            "refused by an instance that never committed"
                        );
                    }
                    Some(other) => panic!("{other:?}"),
                    None => {
                        take_over(&holders, starting.actor_ref().unwrap().child_handle());
                        let actor = within!(starting.into_future()).await.expect("ready");
                        stop_and_wait(&actor).await;
                    }
                }
            })
        })
        .collect();

    within!(entered).await.unwrap();
    // Registered at the commit: found while it initialises (section 7).
    assert_eq!(name.whereis().map(|a| a.id()), Some(first.id()));
    yield_now().await;
    release.send(()).unwrap();
    assert_eq!(within!(first_wait).await.unwrap().unwrap(), first.id());
    stop_and_wait(&first).await;
    for contender in contenders {
        within!(contender).await.unwrap();
    }
    within!(prober).await.unwrap();
    assert_eq!(
        count(&log, "started"),
        holders.lock().unwrap_or_else(|p| p.into_inner()).len(),
        "a refused start ran started()"
    );
    assert!(name.whereis().is_none(), "the name outlived every holder");
}
race!(commit_races_whereis_and_competing_admission);

// ---------------------------------------------------------------------------
// L8/L2: readiness is final
// ---------------------------------------------------------------------------

/// L8/L2 (`ReadyIsFinal`, `NoLostNotice`). A child crashes in its
/// continuation, right after its readiness commit, while its waiter may not
/// have polled yet. The waiter answers `Started` whatever the order, and
/// the crash is an ordinary death: one `Down` to a monitor, one `Exit` to a
/// trapping linked parent, the crash's reason to a non-trapping one. Planted
/// bug 49 (readiness leaves the start marks) diverts the notice of a ready
/// child whose waiter has not polled, and the answer then consumes it.
async fn ready_commit_races_post_ready_death() {
    for edge in [Edge::Monitor, Edge::LinkTrapping, Edge::Link] {
        let (p, log) = parent(edge == Edge::LinkTrapping).await;
        let kid = Kid::new(Then::PanicLater).yields(1);
        let (child, waiter) = start_from(kid, StartOptions::new(), &p, edge);
        let reason = within!(child.wait_exit_async()).await;
        assert!(matches!(reason, ExitReason::Panic(_)), "{reason:?}");
        let answer = within!(waiter).await.unwrap();
        assert!(answer.is_ok(), "{edge:?}: readiness is final: {answer:?}");
        let expected = format!("{reason:?}");
        match edge {
            Edge::Monitor => {
                assert_eq!(downs(&p, &log).await, [format!("down:{expected}")]);
            }
            Edge::LinkTrapping => {
                settle(&p).await;
                assert_eq!(notices(&log, "exit:"), [format!("exit:{expected}")]);
            }
            Edge::Link => {
                assert_eq!(within!(p.wait_exit()).await, reason);
                continue;
            }
        }
        stop_and_wait(&p).await;
    }
}
race!(ready_commit_races_post_ready_death);

// ---------------------------------------------------------------------------
// L2/S7: readiness only while the group admits
// ---------------------------------------------------------------------------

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
        let entered = self
            .entered
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(entered) = entered {
            let _ = entered.send(());
        }
        let gate = self.gate.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
    }
}

/// L2 and S7 (`ReadyOnlyWhileOpen`, `AdmittedOnlyOpen`). First, pinned:
/// the group's admission closes (system shutdown began; a newer root's slow
/// `stopped()` holds the coordinator) while a trapping child is in
/// `started()` and before its own `Shutdown` reaches it: its ready return
/// commits nothing and its start fails `Shutdown` (row 9; planted bug 34).
/// Then free: a start into the group races the system's shutdown. A start
/// refused `Closed` ran no hook; one answered `Started` ends `Shutdown`
/// through `stopped()`; one failed at readiness never runs `stopped()`; no
/// committed child outlives the shutdown.
async fn group_shutdown_during_start() {
    {
        let system = Arc::new(ActorSystem::new().unwrap());
        let group = system.async_group("start-sim-closing", 4).unwrap();
        let (child, child_entered, release_child) = Kid::new(Then::Ready).trap().gated();
        let starting = child.with_options(&group).start();
        within!(child_entered).await.unwrap();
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
        let child_handle = starting.actor_ref().unwrap().child_handle();
        let shutdown = {
            let system = system.clone();
            let members = [child_handle.clone(), newer.child_handle()];
            spawn(async move {
                let complete = system.shutdown(LIMIT).await.complete;
                // Read in the poll that sees the shutdown complete.
                let live: Vec<_> = members
                    .iter()
                    .filter(|m| m.exit_reason().is_none())
                    .map(|m| m.id())
                    .collect();
                (complete, live)
            })
        };
        within!(stop_entered).await.unwrap();
        release_child.send(()).unwrap();
        let result = within!(starting.into_future()).await;
        assert!(
            matches!(
                result,
                Err(StartError::InitExited {
                    reason: ExitReason::Shutdown(None),
                    pending: None
                })
            ),
            "a ready return after the group closed: {:?}",
            result.map(|a| a.id())
        );
        release_stop.send(()).unwrap();
        within!(newer.wait_exit()).await;
        let (complete, live) = within!(shutdown).await.unwrap();
        assert!(complete);
        assert_eq!(
            live,
            Vec::<ActorId>::new(),
            "the shutdown completed before these were published"
        );
    }
    {
        let system = Arc::new(ActorSystem::new().unwrap());
        let group = system.async_group("start-sim-closing-race", 4).unwrap();
        let log = Log::default();
        let kid = Kid::new(Then::Ready).trap().yields(2).log(&log);
        // Set in the poll that commits the start.
        let committed: Arc<Mutex<Option<ChildHandle>>> = Arc::default();
        let starter = {
            let committed = committed.clone();
            spawn(async move {
                yields(2).await;
                let starting = kid.with_options(&group).start();
                let child = starting.actor_ref().ok().map(|a| a.child_handle());
                *committed.lock().unwrap_or_else(|p| p.into_inner()) = child.clone();
                (child, starting.await.map(|_| ()))
            })
        };
        let shutdown = {
            let system = system.clone();
            spawn(async move {
                yield_now().await;
                let complete = system.shutdown(LIMIT).await.complete;
                // A child committed before completion is published by it.
                let live = committed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .filter(|c| c.exit_reason().is_none())
                    .map(|c| c.id());
                (complete, live)
            })
        };
        let (child, answer) = within!(starter).await.unwrap();
        let (complete, live) = within!(shutdown).await.unwrap();
        assert!(complete, "shutdown incomplete");
        assert_eq!(
            live, None,
            "the shutdown completed before the child was published"
        );
        match (&child, &answer) {
            (None, Err(StartError::Closed)) => {
                assert_eq!(count(&log, "started"), 0, "a refused start ran started()");
            }
            (Some(child), Ok(())) => {
                assert_eq!(
                    within!(child.wait_exit_async()).await,
                    ExitReason::Shutdown(None)
                );
                assert_eq!(count(&log, "stopped"), 1, "{:?}", entries(&log));
            }
            (
                Some(child),
                Err(StartError::InitExited {
                    reason: ExitReason::Shutdown(None),
                    pending: None,
                }),
            ) => {
                assert_eq!(child.exit_reason(), Some(ExitReason::Shutdown(None)));
                assert_eq!(count(&log, "stopped"), 0, "a failed start ran stopped()");
            }
            other => panic!("{other:?}"),
        }
        if let Some(child) = child {
            assert!(child.exit_reason().is_some(), "a child outlived shutdown");
        }
    }
}
race!(group_shutdown_during_start);

// ---------------------------------------------------------------------------
// L9: resolution of the signals held during started()
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sig {
    Kill,
    /// An administrative stop (`ChildHandle::stop`).
    Stop,
    Normal,
    Shutdown,
    Panic,
}

impl Sig {
    fn send(self, to: &ChildHandle) {
        match self {
            Sig::Kill => to.kill(),
            Sig::Stop => to.stop(),
            Sig::Normal => to.exit(ExitReason::Normal),
            Sig::Shutdown => to.exit(ExitReason::Shutdown(None)),
            Sig::Panic => to.exit(ExitReason::Panic("held".into())),
        }
    }
    /// The reason of an exit signal.
    fn reason(self) -> Option<ExitReason> {
        match self {
            Sig::Normal => Some(ExitReason::Normal),
            Sig::Shutdown => Some(ExitReason::Shutdown(None)),
            Sig::Panic => Some(ExitReason::Panic("held".into())),
            Sig::Kill | Sig::Stop => None,
        }
    }
}

/// L9 (design 2.3; `IgnoredExitsNormal`, `KillBeforeDIsKilled`,
/// `ReadyReturnCommitsReady`). Signals sent from separate tasks, in an
/// order the scheduler picks, all arrive while `started()` waits on its
/// gate; the decision follows the table's first matching row with the
/// arrival order: a kill wins (row 2, also over `Init::error`); then, for a
/// non-trapping child, the first non-`Normal` signal (row 3); then the
/// returned outcome. An administrative stop decides nothing: a ready start
/// answers `Started` and then exits through `stopped()`, a failed one
/// discards it. A trapping child commits ready and handles the held
/// signals in arrival order. The answer's reason is `wait_exit`'s. Planted
/// bugs 29, 30, 31 and 33.
async fn held_signals_resolve_by_precedence() {
    let cases: [(bool, Then, &[Sig]); 8] = [
        (false, Then::Ready, &[Sig::Shutdown, Sig::Kill]),
        (false, Then::Error, &[Sig::Kill]),
        (
            false,
            Then::Ready,
            &[Sig::Normal, Sig::Shutdown, Sig::Panic],
        ),
        (true, Then::Ready, &[Sig::Shutdown, Sig::Normal]),
        (false, Then::Ready, &[Sig::Stop]),
        (false, Then::Error, &[Sig::Stop]),
        (false, Then::Ready, &[Sig::Stop, Sig::Shutdown]),
        (true, Then::Ready, &[Sig::Stop, Sig::Shutdown]),
    ];
    for (trap, then, sigs) in cases {
        let log = Log::default();
        let mut kid = Kid::new(then).log(&log);
        if trap {
            kid = kid.trap();
        }
        let (kid, entered, release) = kid.gated();
        let starting = kid.start();
        let child = starting.actor_ref().unwrap();
        let handle = child.child_handle();
        within!(entered).await.unwrap();
        let arrivals: Arc<Mutex<Vec<Sig>>> = Arc::default();
        let senders: Vec<_> = sigs
            .iter()
            .enumerate()
            .map(|(i, &sig)| {
                let (handle, arrivals) = (handle.clone(), arrivals.clone());
                spawn(async move {
                    yields(i).await;
                    sig.send(&handle);
                    arrivals.lock().unwrap_or_else(|p| p.into_inner()).push(sig);
                })
            })
            .collect();
        for sender in senders {
            within!(sender).await.unwrap();
        }
        release.send(()).unwrap();
        let answer = within!(starting.into_future()).await.map(|_| ());
        let arrived = arrivals.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let case = format!("trap {trap}, {then:?}, arrivals {arrived:?}");
        let row3 = arrived
            .iter()
            .filter_map(|s| s.reason())
            .find(|r| *r != ExitReason::Normal);
        let stop = arrived.contains(&Sig::Stop);
        if arrived.contains(&Sig::Kill) {
            assert!(
                matches!(
                    &answer,
                    Err(StartError::InitExited {
                        reason: ExitReason::Killed,
                        pending: None
                    })
                ),
                "{case}: a kill is row 2: {answer:?}"
            );
        } else if let (false, Some(reason)) = (trap, row3) {
            assert_eq!(
                answered_reason(&answer),
                Some(reason.clone()),
                "{case}: the first held non-Normal signal is row 3: {answer:?}"
            );
            assert!(matches!(answer, Err(StartError::InitExited { .. })));
        } else if then == Then::Error {
            assert!(
                matches!(answer, Err(StartError::InitFailed { pending: None, .. })),
                "{case}: an administrative stop decides nothing: {answer:?}"
            );
        } else {
            assert!(answer.is_ok(), "{case}: {answer:?}");
            if stop {
                // Held, then applied after the ready commit, through stopped().
                assert_eq!(within!(handle.wait_exit_async()).await, ExitReason::Normal);
                assert_eq!(count(&log, "stopped"), 1, "{case}: {:?}", entries(&log));
            } else {
                child.request(Ping).await.unwrap();
                let expected: Vec<String> = arrived
                    .iter()
                    .filter_map(|s| s.reason())
                    .map(|r| format!("exit:{r:?}"))
                    .collect();
                assert_eq!(notices(&log, "exit:"), expected, "{case}");
                stop_and_wait(&child).await;
            }
        }
        let reason = within!(handle.wait_exit_async()).await;
        if let Some(answered) = answered_reason(&answer) {
            assert_eq!(
                answered, reason,
                "{case}: the answer and wait_exit disagree"
            );
            assert_eq!(
                count(&log, "stopped"),
                0,
                "{case}: a failed start ran stopped()"
            );
        }
    }
}
race!(held_signals_resolve_by_precedence);

// ---------------------------------------------------------------------------
// L9: a trapping child whose parent exits during started()
// ---------------------------------------------------------------------------

/// L9 (`ContinueFirst`, `ParentExitReachesChild`). A trapping child that
/// returns a continuation, linked to a parent whose exit (`Normal` by an
/// administrative stop, or `Shutdown` by an exit signal) races the end of
/// `started()`. Whether the exit is held or arrives after readiness, the
/// child commits ready, runs its continuation first, then handles the
/// parent's exit and ends with its reason through `stopped()`. Planted bug
/// 31 fails the start on the held `Shutdown`; planted bug 47 runs the
/// continuation behind the queued exit.
async fn trapping_child_parent_exit_during_started() {
    for abnormal in [false, true] {
        let (p, _) = parent(false).await;
        let log = Log::default();
        let (kid, entered, release) = Kid::new(Then::Continue).trap().log(&log).gated();
        let (child, waiter) = start_from(kid, StartOptions::new(), &p, Edge::Link);
        within!(entered).await.unwrap();
        let expected = if abnormal {
            ExitReason::Shutdown(None)
        } else {
            ExitReason::Normal
        };
        let ender = {
            let p = p.child_handle();
            spawn(async move {
                yield_now().await;
                if abnormal {
                    p.exit(ExitReason::Shutdown(None));
                } else {
                    p.stop();
                }
            })
        };
        let releaser = spawn(async move {
            yields(2).await;
            release.send(()).unwrap();
        });
        within!(ender).await.unwrap();
        within!(releaser).await.unwrap();
        assert_eq!(within!(p.wait_exit()).await, expected);
        let answer = within!(waiter).await.unwrap();
        // An exit by a signal abandons a parent's pending wait (OTP: the
        // caller dies at once).
        assert!(
            answer.is_ok() || (abnormal && matches!(answer, Err(StartError::ParentExited))),
            "abnormal {abnormal}: {answer:?}"
        );
        assert_eq!(within!(child.wait_exit_async()).await, expected);
        let seen: Vec<String> = entries(&log).into_iter().filter(|e| e != "drop").collect();
        assert_eq!(
            seen,
            ["started", "continue", "stopped"],
            "abnormal {abnormal}"
        );
    }
}
race!(trapping_child_parent_exit_during_started);

// ---------------------------------------------------------------------------
// L10: the continuation runs first
// ---------------------------------------------------------------------------

/// L10 (`ContinueFirst`). Two peers send to a child, before, during and
/// after its `started()`, in an order the scheduler picks. The
/// continuation is the first turn after readiness, ahead of every message
/// that arrived during `started()`, and each peer's messages keep their
/// order. Planted bug 47 queues the continuation behind them.
async fn continuation_races_peer_send() {
    for waiting in [false, true] {
        let log = Log::default();
        let kid = Kid::new(Then::Continue).yields(3).log(&log);
        let (child, waiter) = if waiting {
            let starting = kid.start();
            let child = starting.actor_ref().unwrap();
            (
                child,
                Some(spawn(async move { starting.await.map(|_| ()) })),
            )
        } else {
            (kid.spawn(), None)
        };
        let peers: Vec<_> = (0..2u8)
            .map(|sender| {
                let child = child.clone();
                spawn(async move {
                    yields(sender as usize).await;
                    for seq in 0..3u8 {
                        child.send(Work(sender, seq)).unwrap();
                        yield_now().await;
                    }
                    child.request(Work(sender, 3)).await.unwrap();
                })
            })
            .collect();
        for peer in peers {
            within!(peer).await.unwrap();
        }
        if let Some(waiter) = waiter {
            assert!(within!(waiter).await.unwrap().is_ok());
        }
        let seen = entries(&log);
        assert_eq!(
            &seen[..2],
            ["started", "continue"],
            "the continuation is not the first turn: {seen:?}"
        );
        for sender in 0..2u8 {
            let order: Vec<String> = notices(&log, &format!("work:{sender}:"));
            let expected: Vec<String> = (0..4).map(|n| format!("work:{sender}:{n}")).collect();
            assert_eq!(order, expected, "per-sender order");
        }
        stop_and_wait(&child).await;
    }
}
race!(continuation_races_peer_send);

// ---------------------------------------------------------------------------
// X5: the edge exists before started()
// ---------------------------------------------------------------------------

/// X5 (`LinkBeforeStarted`, `FailureFlushed`). A child panics in
/// `started()`, at once or after a yield, while its waiter runs at a time
/// the scheduler picks. The start edge was committed before `started()`
/// began, so its notice is the panic's: consumed by the error for a
/// trapping parent and a monitor, applied to a non-trapping parent, which
/// then ends with the child's reason. Directly: when `started()` begins
/// (before its first await), the child is linked to its parent, or its
/// parent monitors it. Planted bug 44 (the link installed by a task after
/// dispatch) fails that check whenever the child runs first, and lets the
/// child die unlinked: the late link then reports `NoProc`.
async fn child_dies_in_started_racing_commit() {
    for edge in [Edge::LinkTrapping, Edge::Link, Edge::Monitor] {
        for delay in [0, 1] {
            let (p, log) = parent(edge == Edge::LinkTrapping).await;
            let (kid, edges) = Kid::new(Then::Panic).yields(delay).probe(&p.child_handle());
            let (child, waiter) = start_from(kid, StartOptions::new(), &p, edge);
            let answer = within!(waiter).await.unwrap();
            let reason = within!(child.wait_exit_async()).await;
            let (links, monitors) = edges
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
                .expect("started() ran");
            match edge {
                Edge::Monitor => assert!(
                    monitors.contains(&child.id()),
                    "the monitor was not installed when started() began: {monitors:?}"
                ),
                _ => assert!(
                    links.contains(&p.id()),
                    "the link was not installed when started() began: {links:?}"
                ),
            }
            assert!(matches!(reason, ExitReason::Panic(_)), "{reason:?}");
            assert_eq!(answered_reason(&answer), Some(reason.clone()), "{answer:?}");
            match edge {
                Edge::LinkTrapping => {
                    settle(&p).await;
                    assert_eq!(notices(&log, "exit:"), Vec::<String>::new(), "not consumed");
                }
                Edge::Monitor => {
                    assert_eq!(downs(&p, &log).await, Vec::<String>::new(), "not consumed");
                }
                Edge::Link => {
                    assert_eq!(within!(p.wait_exit()).await, reason, "the link was late");
                    continue;
                }
            }
            stop_and_wait(&p).await;
        }
    }
}
race!(child_dies_in_started_racing_commit);

// ---------------------------------------------------------------------------
// X5: the parent's exit during the child's start
// ---------------------------------------------------------------------------

/// A parent that begins its own exit, then tries a `start_link` in the same
/// turn.
struct StopsThenLinks {
    log: Log,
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
        let kid = Kid::new(Then::Ready).log(&self.log);
        reply.reply(kid.start_link(ctx).await.map(|_| ()));
    }
}

/// What a `Launcher` saw: whether it was signalled, and its child.
type Launched = Arc<Mutex<Option<(bool, Option<ChildHandle>)>>>;

/// A parent that starts a linked child from a turn, after yielding.
struct Launcher {
    log: Log,
    signalled: Arc<AtomicBool>,
    launched: Launched,
    result: Arc<Mutex<Option<Result<(), StartError>>>>,
}
impl Actor for Launcher {}

struct Launch;
impl Message for Launch {
    type Result = ();
}
impl Handler<Launch> for Launcher {
    async fn handle(&mut self, _: Launch, reply: PendingReply<'_, ()>, ctx: &Context<Self>) {
        reply.reply(());
        yields(2).await;
        // Read in the poll that commits the start: a kill recorded before
        // it arrived before the commit.
        let signalled = self.signalled.load(Ordering::SeqCst);
        let starting = Kid::new(Then::Ready)
            .yields(2)
            .log(&self.log)
            .start_link(ctx);
        let child = starting.actor_ref().ok().map(|a| a.child_handle());
        *self.launched.lock().unwrap_or_else(|p| p.into_inner()) = Some((signalled, child));
        let result = starting.await.map(|_| ());
        *self.result.lock().unwrap_or_else(|p| p.into_inner()) = Some(result);
    }
}

/// A parent whose turn starts a gated linked child and waits for it.
struct GatedLauncher {
    kid: Arc<Mutex<Option<Kid>>>,
    launched: Arc<Mutex<Option<ChildHandle>>>,
    result: Arc<Mutex<Option<Result<(), StartError>>>>,
}
impl Actor for GatedLauncher {}
impl Handler<Launch> for GatedLauncher {
    async fn handle(&mut self, _: Launch, reply: PendingReply<'_, ()>, ctx: &Context<Self>) {
        reply.reply(());
        let kid = self.kid.lock().unwrap_or_else(|p| p.into_inner()).take();
        let starting = kid.expect("one launch").start_link(ctx);
        *self.launched.lock().unwrap_or_else(|p| p.into_inner()) =
            starting.actor_ref().ok().map(|a| a.child_handle());
        let result = starting.await.map(|_| ());
        *self.result.lock().unwrap_or_else(|p| p.into_inner()) = Some(result);
    }
}

/// X5 (`NoEdgeToDeadParent`, `ParentExitReachesChild`). First, pinned: a
/// parent whose exit has begun (its own `ctx.stop()`, still in its turn)
/// refuses `start_link` at stage 1. Then free: a kill of the parent races
/// its turn's `start_link`. A start whose commit came after the kill is
/// refused `ParentExited` and runs nothing; a child committed before it is
/// linked, gets the parent's `Killed` (held during `started()`, or after
/// readiness) and never outlives it. Planted bug 32 (the stage-1 check
/// misses a requested exit) commits the link to the dying parent.
async fn parent_stops_during_child_started() {
    {
        // Pinned: the parent is killed while its linked child is inside
        // `started()`. The parent dies `Killed`; its wait for the child is
        // answered `ParentExited`; its `Killed` reaches the child through
        // the start edge, held until `started()` returns: the non-trapping
        // child ends `Killed` without `stopped()`.
        let log = Log::default();
        let (kid, entered, release) = Kid::new(Then::Ready).log(&log).gated();
        let kid = Arc::new(Mutex::new(Some(kid)));
        let launched: Arc<Mutex<Option<ChildHandle>>> = Arc::default();
        let result = Arc::default();
        let p = GatedLauncher {
            kid: kid.clone(),
            launched: launched.clone(),
            result: Arc::clone(&result),
        }
        .start()
        .await
        .unwrap();
        p.request(Launch).await.unwrap();
        within!(entered).await.unwrap();
        let child = launched
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .expect("committed before started()");
        p.child_handle().kill();
        assert_eq!(within!(p.wait_exit()).await, ExitReason::Killed);
        assert!(
            child.exit_reason().is_none(),
            "the child died before started() returned"
        );
        release.send(()).unwrap();
        assert_eq!(within!(child.wait_exit_async()).await, ExitReason::Killed);
        assert_eq!(count(&log, "stopped"), 0, "a failed start ran stopped()");
        let answer = result.lock().unwrap_or_else(|p| p.into_inner()).clone();
        assert!(
            matches!(answer, Some(Err(StartError::ParentExited))),
            "the killed parent's wait: {answer:?}"
        );
    }
    {
        let log = Log::default();
        let parent = StopsThenLinks { log: log.clone() }.start().await.unwrap();
        let result = within!(parent.request(StopThenLink)).await.unwrap();
        assert!(
            matches!(result, Err(StartError::ParentExited)),
            "{result:?}"
        );
        within!(parent.wait_exit()).await;
        assert_eq!(count(&log, "started"), 0);
    }
    {
        let log = Log::default();
        let signalled = Arc::new(AtomicBool::new(false));
        let launched = Arc::default();
        let result = Arc::default();
        let p = Launcher {
            log: log.clone(),
            signalled: signalled.clone(),
            launched: Arc::clone(&launched),
            result: Arc::clone(&result),
        }
        .start()
        .await
        .unwrap();
        p.request(Launch).await.unwrap();
        let killer = {
            let p = p.child_handle();
            spawn(async move {
                yields(2).await;
                p.kill();
                signalled.store(true, Ordering::SeqCst);
            })
        };
        within!(killer).await.unwrap();
        assert_eq!(within!(p.wait_exit()).await, ExitReason::Killed);
        let (signalled_first, child) = launched
            .lock()
            .unwrap()
            .clone()
            .expect("the turn reached its start_link");
        let answer = result
            .lock()
            .unwrap()
            .clone()
            .expect("the turn finished before the parent's death");
        // The kill and its flag are one poll, as are the flag's read and
        // the commit: unsignalled means the commit came first.
        if !signalled_first {
            assert!(
                child.is_some(),
                "a start_link refused although it committed before the kill: {answer:?}"
            );
        }
        if signalled_first {
            assert!(
                child.is_none(),
                "a start_link committed to a parent whose exit began"
            );
            assert!(
                matches!(answer, Err(StartError::ParentExited)),
                "{answer:?}"
            );
            assert_eq!(count(&log, "started"), 0);
        }
        if let Some(child) = child {
            assert_eq!(within!(child.wait_exit_async()).await, ExitReason::Killed);
            assert!(
                matches!(
                    answer,
                    Ok(())
                        | Err(StartError::ParentExited)
                        | Err(StartError::InitExited {
                            reason: ExitReason::Killed,
                            pending: None
                        })
                ),
                "{answer:?}"
            );
        }
    }
}
race!(parent_stops_during_child_started);

// ---------------------------------------------------------------------------
// X8: disposition of a failed start's notice
// ---------------------------------------------------------------------------

/// X8 (`FailureFlushed`, `NoticeOnce`, `FailureEndsNonTrappingParent`,
/// `NormalFailureSparesParent`). A child fails `started()` (`Init::error`,
/// a panic, `Init::stop(Shutdown)`) while its waiter polls at a time the
/// scheduler picks. The answer carries `wait_exit`'s reason; a trapping
/// parent and a monitor get no notice (the error consumed it); a
/// non-trapping parent ends with a non-`Normal` reason and survives a
/// `Normal` one. Planted bugs 26 and 27.
async fn failure_races_ack() {
    for then in [Then::Error, Then::Panic, Then::Stop] {
        for edge in [Edge::LinkTrapping, Edge::Link, Edge::Monitor] {
            let (p, log) = parent(edge == Edge::LinkTrapping).await;
            let kid = Kid::new(then).yields(1);
            let (child, waiter) = start_from(kid, StartOptions::new(), &p, edge);
            // The child's publication, read in the poll that takes the
            // answer: an answer before publication finds none.
            let waiter = {
                let child = child.clone();
                spawn(async move {
                    let answer = waiter.await.unwrap();
                    (answer, child.exit_reason())
                })
            };
            let (answer, published) = within!(waiter).await.unwrap();
            let case = format!("{then:?} {edge:?}");
            let expected = match then {
                Then::Panic => ExitReason::Panic("panic in started(): init panic".into()),
                Then::Stop => ExitReason::Shutdown(None),
                _ => ExitReason::Normal,
            };
            assert_eq!(
                published,
                Some(expected.clone()),
                "{case}: answered {answer:?} before publication, or with another reason"
            );
            assert_eq!(
                answered_reason(&answer),
                Some(expected.clone()),
                "{case}: {answer:?}"
            );
            let reason = within!(child.wait_exit_async()).await;
            assert_eq!(reason, expected, "{case}");
            match edge {
                Edge::LinkTrapping => {
                    settle(&p).await;
                    assert_eq!(notices(&log, "exit:"), Vec::<String>::new(), "{case}");
                }
                Edge::Monitor => {
                    assert_eq!(downs(&p, &log).await, Vec::<String>::new(), "{case}");
                }
                Edge::Link if reason != ExitReason::Normal => {
                    assert_eq!(within!(p.wait_exit()).await, reason, "{case}");
                    continue;
                }
                Edge::Link => {
                    settle(&p).await;
                    assert!(
                        p.child_handle().is_alive(),
                        "{case}: a Normal failure killed P"
                    );
                }
            }
            stop_and_wait(&p).await;
        }
    }
}
race!(failure_races_ack);

// ---------------------------------------------------------------------------
// X8: abandonment
// ---------------------------------------------------------------------------

/// X8 abandonment (`AbandonedNoticeDelivered`, `NoLostNotice`). A start's
/// wait is dropped unanswered, early or after the child's publication (and
/// then before or after the monitor's waiter parked the `Down`), as the
/// scheduler picks. The child failed (`Init::error`, a panic) or timed out
/// (`InitTimeout`, ending `Killed`). Its notice is delivered exactly once,
/// as an ordinary one: one `Exit` to a trapping parent, one `Down` to a
/// monitor, the reason applied to a non-trapping parent. Planted bugs 45
/// (a diverted `Down` dropped with the wait) and 50 (a waiting `TimedOut`
/// notice dropped at publication, so a later abandonment kills nobody).
async fn abandon_races_publication() {
    let cases = [
        (Then::Error, Edge::LinkTrapping, false),
        (Then::Panic, Edge::Link, false),
        (Then::Error, Edge::Monitor, false),
        (Then::Panic, Edge::Monitor, false),
        (Then::Ready, Edge::Link, true),
        (Then::Ready, Edge::LinkTrapping, true),
        (Then::Ready, Edge::Monitor, true),
    ];
    for (then, edge, timeout) in cases {
        for late in [false, true] {
            let (p, log) = parent(edge == Edge::LinkTrapping).await;
            let (kid, options) = if timeout {
                (
                    Kid::new(then).nap(ms(20)),
                    StartOptions::new().init_timeout(ms(5)),
                )
            } else {
                (Kid::new(then).yields(1), StartOptions::new())
            };
            let ctx = p.context();
            let (child, dropper) = match edge {
                Edge::Monitor => {
                    let starting = kid.with_options(options).start_monitor(&ctx);
                    let child = starting.actor_ref().unwrap().child_handle();
                    let watched = child.clone();
                    let dropper = spawn(async move {
                        if late {
                            watched.wait_exit_async().await;
                        }
                        yield_now().await;
                        drop(starting);
                    });
                    (child, dropper)
                }
                _ => {
                    let starting = kid.with_options(options).start_link(&ctx);
                    let child = starting.actor_ref().unwrap().child_handle();
                    let watched = child.clone();
                    let dropper = spawn(async move {
                        if late {
                            watched.wait_exit_async().await;
                        }
                        yield_now().await;
                        drop(starting);
                    });
                    (child, dropper)
                }
            };
            within!(dropper).await.unwrap();
            let reason = within!(child.wait_exit_async()).await;
            let case = format!("{then:?} {edge:?} timeout {timeout} late {late}: {reason:?}");
            if timeout {
                assert_eq!(reason, ExitReason::Killed, "{case}");
            }
            match edge {
                Edge::LinkTrapping => {
                    settle(&p).await;
                    assert_eq!(
                        notices(&log, "exit:"),
                        [format!("exit:{reason:?}")],
                        "{case}"
                    );
                }
                Edge::Monitor => {
                    assert_eq!(
                        downs(&p, &log).await,
                        [format!("down:{reason:?}")],
                        "{case}"
                    );
                }
                Edge::Link => {
                    assert_ne!(reason, ExitReason::Normal);
                    assert_eq!(within!(p.wait_exit()).await, reason, "{case}");
                    continue;
                }
            }
            stop_and_wait(&p).await;
        }
    }
}
race!(abandon_races_publication);

// ---------------------------------------------------------------------------
// S8: the scope deadline
// ---------------------------------------------------------------------------

/// A managed parent whose `stopped()` waits on a gate.
struct StuckParent {
    gate: Mutex<Option<oneshot::Receiver<()>>>,
}
impl Actor for StuckParent {
    async fn stopped(&mut self, _: &Context<Self>) {
        let gate = self.gate.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
    }
}

/// S8 (`DeadlineKillsAllOwned`, `OwnedScopeFinishes`). The scope deadline
/// is anchored at the owner's exit begin: a parent stuck in `stopped()`
/// (before its D, so never published and its members never get the polite
/// `Shutdown`) delays nothing, and at its `shutdown_timeout` (5 s) its
/// owned member is killed. Planted bug 48 anchors the deadline at the
/// owner's scope completion, which waits for that member.
async fn parent_stuck_before_d_does_not_delay_member_kill() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("start-sim-stuck", 4).unwrap();
    let (release, gate) = oneshot::channel();
    let parent = StuckParent {
        gate: Mutex::new(Some(gate)),
    }
    .with_options(&group)
    .start()
    .await
    .unwrap();
    let child = Kid::new(Then::Ready)
        .yields(1)
        .start_link(&parent.context())
        .await
        .unwrap();
    let began = spawned_rt::time::Instant::now();
    parent.child_handle().stop();
    assert_eq!(within!(child.wait_exit()).await, ExitReason::Killed);
    assert!(
        began.elapsed() >= Duration::from_secs(5),
        "killed before the deadline"
    );
    assert!(parent.child_handle().is_alive(), "the parent was not stuck");
    release.send(()).unwrap();
    within!(parent.wait_exit()).await;
    assert!(system.shutdown(LIMIT).await.complete);
}
race!(parent_stuck_before_d_does_not_delay_member_kill);

// ---------------------------------------------------------------------------
// T5: the init timer against the readiness commit
// ---------------------------------------------------------------------------

/// T5 (`TimeoutNeverKillsReady`, `ResultMatchesCommit`). `started()`
/// returns before, at and after the init timer's instant, the timer task
/// and the child polled in either order at equal instants. A start answered
/// `Started` is never killed by its timer (a request after the expiry is
/// answered), `ready()` agrees with the waiter, and a timed-out one answers
/// `InitTimeout` and ends `Killed`. On the simulator the outcome is the
/// instant's: ready strictly before it, timed out at or after it. Planted
/// bug 55 (a decision after the instant commits ready while the timer task
/// has not run) fails it; planted bug 25 needs the late timer task of
/// `late_timer_task_after_a_ready_commit`.
async fn timeout_races_ready_commit() {
    let expiry = ms(50);
    for (took, ready_on_sim) in [(25, true), (49, true), (50, false), (51, false)] {
        let starting = Kid::new(Then::Ready)
            .nap(ms(took))
            .with_options(StartOptions::new().init_timeout(expiry))
            .start();
        let actor = starting.actor_ref().unwrap();
        let observer = {
            let actor = actor.clone();
            spawn(async move { actor.ready().await })
        };
        let result = within!(starting.into_future()).await.map(|_| ());
        let observed = within!(observer).await.unwrap();
        if cfg!(spawned_sim) {
            assert_eq!(result.is_ok(), ready_on_sim, "took {took} ms: {result:?}");
        }
        assert_eq!(
            result.is_ok(),
            observed.is_ok(),
            "ready() disagrees with the waiter: {result:?} {observed:?}"
        );
        match result {
            Ok(()) => {
                // Past the expiry: the timer has run and lost.
                sleep(expiry).await;
                assert!(
                    actor.request(Ping).await.is_ok(),
                    "a child answered Started was killed by the init timer (took {took} ms)"
                );
                stop_and_wait(&actor).await;
            }
            Err(StartError::InitTimeout { pending: None }) => {
                assert_eq!(within!(actor.wait_exit()).await, ExitReason::Killed);
                assert!(matches!(observed, Err(StartError::InitTimeout { .. })));
            }
            other => panic!("took {took} ms: {other:?}"),
        }
    }
}
race!(timeout_races_ready_commit);

/// A child that returns ready shortly before its init timer's instant and
/// then keeps the executor busy from a task it spawned in `started()`.
struct ReadyThenBusy {
    took: Duration,
    spins: usize,
    busy: Arc<Mutex<Option<spawned_rt::tasks::JoinHandle<()>>>>,
}
impl Actor for ReadyThenBusy {
    async fn started(&mut self, _: &Context<Self>) {
        sleep(self.took).await;
        // Spawned in the poll that commits ready, so it is runnable beside
        // the timer task the commit cancels.
        let spins = self.spins;
        *self.busy.lock().unwrap_or_else(|p| p.into_inner()) = Some(spawn(async move {
            for _ in 0..spins {
                yield_now().await;
            }
        }));
    }
}
impl Handler<Ping> for ReadyThenBusy {
    async fn handle(&mut self, _: Ping, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        reply.reply(());
    }
}

/// T5 (`TimeoutNeverKillsReady`): the cancelled timer task runs late. A
/// child commits ready 1 ms before its init timer's instant; the commit
/// cancels the timer task, but a busy task keeps the executor running, so
/// the simulator's clock creeps (after `SPAWNED_SIM_SPIN` busy polls) past
/// the instant before the scheduler may poll the timer task. Its sleep then
/// completes, and the timer finds the start committed and does nothing: the
/// ready child is never killed. Planted bug 25 (the timer commits over a
/// ready commitment) kills it whenever the timer task runs after the creep.
async fn late_timer_task_after_a_ready_commit() {
    let busy: Arc<Mutex<Option<spawned_rt::tasks::JoinHandle<()>>>> = Arc::default();
    let starting = ReadyThenBusy {
        took: ms(4),
        // One creep (10,000 busy polls by default) passes the instant.
        spins: 12_000,
        busy: busy.clone(),
    }
    .with_options(StartOptions::new().init_timeout(ms(5)))
    .start();
    let actor = starting.actor_ref().unwrap();
    let result = within!(starting.into_future()).await.map(|_| ());
    if cfg!(spawned_sim) {
        assert!(result.is_ok(), "ready 1 ms before the instant: {result:?}");
    }
    let busy = busy.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(busy) = busy {
        within!(busy).await.unwrap();
    }
    if result.is_ok() {
        sleep(ms(5)).await;
        assert!(
            actor.request(Ping).await.is_ok(),
            "a child answered Started was killed by its init timer: {:?}",
            actor.child_handle().exit_reason()
        );
        stop_and_wait(&actor).await;
    }
}
race!(late_timer_task_after_a_ready_commit, 100, 40);

// ---------------------------------------------------------------------------
// S8: ownership against the owner's shutdown
// ---------------------------------------------------------------------------

/// S8 (`OwnerRefusalOnlyOnShutdown`, `PPublish`, `GenDoneMeansOwnedDone`,
/// `InheritedPlacement`). First, pinned: a managed parent exits `Normal`
/// while its owned linked child is in `started()`; the child gets the
/// `Shutdown` its scope sends at the parent's publication, held until
/// `started()` returns: a trapping child commits ready and ends `Shutdown`
/// through `stopped()`, a non-trapping one fails its start with it. Then
/// free: the system's shutdown races a managed parent's `start_link`. The
/// child inherits the parent's group (S7), is owned by its scope, and is
/// done when the shutdown completes. Planted bug 43 (`start_link` ignores
/// the parent's group) leaves the child unmanaged, so it outlives the
/// shutdown.
async fn parent_shutdown_racing_child_start() {
    {
        let system = ActorSystem::new().unwrap();
        let group = system.async_group("start-sim-owned", 4).unwrap();
        for trap in [true, false] {
            let parent = Kid::new(Then::Ready)
                .with_options(&group)
                .start()
                .await
                .unwrap();
            let mut kid = Kid::new(Then::Ready);
            if trap {
                kid = kid.trap();
            }
            let (kid, entered, release) = kid.gated();
            let starting = kid.start_link(&parent.context());
            let handle = starting.actor_ref().unwrap().child_handle();
            within!(entered).await.unwrap();
            assert_eq!(stop_and_wait(&parent).await, ExitReason::Normal);
            release.send(()).unwrap();
            let result = within!(starting.into_future()).await;
            if trap {
                assert!(result.is_ok(), "{:?}", result.err());
            } else {
                assert!(
                    matches!(
                        result,
                        Err(StartError::InitExited {
                            reason: ExitReason::Shutdown(None),
                            ..
                        })
                    ),
                    "{:?}",
                    result.map(|a| a.id())
                );
            }
            assert_eq!(
                within!(handle.wait_exit_async()).await,
                ExitReason::Shutdown(None)
            );
        }
        assert!(system.shutdown(LIMIT).await.complete);
    }
    {
        let system = Arc::new(ActorSystem::new().unwrap());
        let group = system.async_group("start-sim-owner-shutdown", 4).unwrap();
        let p = Kid::new(Then::Ready)
            .with_options(&group)
            .start()
            .await
            .unwrap();
        let log = Log::default();
        let kid = Kid::new(Then::Ready).yields(2).log(&log);
        let placed = kid.group.clone();
        let ctx = p.context();
        let committed: Arc<Mutex<Option<ChildHandle>>> = Arc::default();
        let starter = {
            let committed = committed.clone();
            spawn(async move {
                yield_now().await;
                let starting = kid.start_link(&ctx);
                let child = starting.actor_ref().ok().map(|a| a.child_handle());
                *committed.lock().unwrap_or_else(|p| p.into_inner()) = child.clone();
                (child, starting.await.map(|_| ()))
            })
        };
        let shutdown = {
            let system = system.clone();
            let owner = p.child_handle();
            spawn(async move {
                yield_now().await;
                let complete = system.shutdown(LIMIT).await.complete;
                // Read in the poll that sees the shutdown complete: the
                // owner and a child committed before it are published.
                let child = committed.lock().unwrap_or_else(|p| p.into_inner()).clone();
                let live: Vec<_> = std::iter::once(owner)
                    .chain(child)
                    .filter(|m| m.exit_reason().is_none())
                    .map(|m| m.id())
                    .collect();
                (complete, live)
            })
        };
        let (child, answer) = within!(starter).await.unwrap();
        let (complete, live) = within!(shutdown).await.unwrap();
        assert!(complete, "shutdown incomplete");
        assert_eq!(
            live,
            Vec::<ActorId>::new(),
            "the shutdown completed before these were published"
        );
        match child {
            Some(child) => {
                assert!(
                    child.exit_reason().is_some(),
                    "an owned child outlived its owner's shutdown"
                );
                if count(&log, "started") > 0 {
                    assert_eq!(
                        *placed.lock().unwrap_or_else(|p| p.into_inner()),
                        Some(group.name()),
                        "start_link did not inherit the parent's group"
                    );
                }
            }
            None => {
                assert!(
                    matches!(answer, Err(StartError::ParentExited | StartError::Closed)),
                    "{answer:?}"
                );
                assert_eq!(count(&log, "started"), 0);
            }
        }
    }
}
race!(parent_shutdown_racing_child_start);

// ---------------------------------------------------------------------------
// S9: names
// ---------------------------------------------------------------------------

/// S9 (`NameUnique`, `NameKeptWhileLive`, `NameFreeBeforeObservation`).
/// Three tasks start, fail and stop instances of one name in rounds while
/// a prober looks it up. At most one committed instance holds the name at
/// a time; a refusal names a live holder; `whereis` never returns a
/// published instance; when a start's failure or its `wait_exit` is
/// observed, the name no longer points to it (a failed named start can be
/// retried at once). Planted bug 46 (the name registered at the child's
/// first poll) admits a second holder.
async fn name_registration_race() {
    let name = unique_name("reuse");
    let holders = Holders::default();
    let prober = {
        let (name, holders) = (name.clone(), holders.clone());
        spawn(async move {
            for _ in 0..40 {
                if let Some(found) = name.whereis() {
                    assert!(
                        found.child_handle().exit_reason().is_none(),
                        "whereis returned a published instance"
                    );
                    assert!(committed(&holders, found.id()));
                }
                yield_now().await;
            }
        })
    };
    let tasks: Vec<_> = (0..3usize)
        .map(|i| {
            let (name, holders) = (name.clone(), holders.clone());
            spawn(async move {
                for round in 0..3usize {
                    yields((i + round) % 3).await;
                    let then = if (i + round) % 2 == 0 {
                        Then::Error
                    } else {
                        Then::Ready
                    };
                    let starting = Kid::new(then)
                        .yields(1)
                        .with_options(StartOptions::new().name(name.clone()))
                        .start();
                    if let Some(refused) = starting.actor_ref().err().cloned() {
                        match refused {
                            StartError::AlreadyStarted {
                                existing: Some(existing),
                                ..
                            } => {
                                assert!(
                                    existing.exit_reason().is_none(),
                                    "refused by a published holder"
                                );
                                assert!(committed(&holders, existing.id()));
                            }
                            other => panic!("{other:?}"),
                        }
                        continue;
                    }
                    let me = starting.actor_ref().unwrap().child_handle();
                    take_over(&holders, me.clone());
                    match (then, within!(starting.into_future()).await) {
                        (Then::Ready, Ok(actor)) => {
                            yield_now().await;
                            assert_eq!(stop_and_wait(&actor).await, ExitReason::Normal);
                        }
                        (Then::Error, Err(StartError::InitFailed { pending: None, .. })) => {}
                        (then, other) => panic!("{then:?}: {:?}", other.map(|a| a.id())),
                    }
                    assert_ne!(
                        name.whereis().map(|a| a.id()),
                        Some(me.id()),
                        "the name outlived its holder's publication"
                    );
                }
            })
        })
        .collect();
    for task in tasks {
        within!(task).await.unwrap();
    }
    within!(prober).await.unwrap();
    assert!(name.whereis().is_none());
}
race!(name_registration_race);
