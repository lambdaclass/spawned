//! Interprets a [`Scenario`] inside one simulated world and checks the
//! semantics contract. Everything here runs on the simulator's root task, in
//! input order; the only iteration over hashed collections is for lookups,
//! so a run is a function of the input, the seed and the strategy.

use crate::fault::{Answer, Bomb, Fx};
use crate::scenario::*;
use crate::world::{
    factory_call, factory_outcome, holder, now, reason, start_prefix, Act, Do, Outcome, Sites,
    StartAns, StartRec, SupInst, TimerRec, TimerTag, Worker, World,
};
use spawned_concurrency::{
    introspection::Placement as Placed,
    registry,
    supervision::{
        Backoff, ChildSnapshot, ChildSpec, ChildStart, ChildStartError, ChildState, FactoryContext,
        RestartMode, SupervisedChild, SupervisedSupervisor, Supervisor, SupervisorBuilder,
        SupervisorConfig, SupervisorError, SupervisorSpec, SupervisorStrategy,
    },
    system::{ActorSystem, ExecutionGroup, ShutdownReport},
    tasks::{
        send_after, send_interval, Actor, ActorRef, ActorStart, Backend, Context, Handler, Name,
        StartOptions, Starting, TimerHandle,
    },
    ActorError, ActorId, ChildHandle, Down, ExitReason, MonitorRef, PendingReply, StartError,
};
use spawned_rt::tasks::{self as rt, sim, JoinHandle};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};

/// Generous deadline: every hook and handler sleep is bounded far below it,
/// so a shutdown or fence that misses it is a liveness failure.
const LONG: Duration = Duration::from_secs(600);
/// Virtual time a supervisor's initial start may take before it is cancelled.
const START_LIMIT: Duration = Duration::from_secs(30);
/// Virtual time teardown cleanup may take before leftovers count as leaks.
const LEAK_WAIT: Duration = Duration::from_secs(120);
const MAX_ACTORS: usize = 16;
const MAX_ROOTS: usize = 4;
const MAX_SYSTEMS: usize = 3;
const MAX_CHILDREN: usize = 4;
const MAX_TIMERS: usize = 16;
/// Monitors tracked (inside and outside); later monitor commands are no-ops.
const MAX_MONITORS: usize = 128;
const MAX_PENDING: usize = 16;
const REGISTERED_PREFIX: &str = "fz-reg-";
/// How far apart an init timeout and `started()`'s sleep must be for the
/// plan to predict which wins.
const TIMER_MARGIN_MS: u64 = 100;

/// What one run leaves for its caller (`crate::Run`): violation details
/// and injection-site statistics. Each `execute` owns its own (the simulator
/// runs every run on a fresh thread, and tests run in parallel), and a run
/// resets it on entry, so nothing carries over from another run.
#[derive(Debug, Clone, Default)]
pub struct Report {
    /// Violations of a failing run (kind: detail).
    pub details: Vec<String>,
    pub sites: Sites,
}

struct Sys {
    system: Option<ActorSystem>,
    groups: Vec<ExecutionGroup>,
    /// `shutdown` was awaited: admission must be closed.
    shut: bool,
}

struct Standalone {
    aref: ActorRef<Worker>,
    instance: usize,
    sys: Option<usize>,
}

enum Slot {
    Worker(SupervisedChild<Worker>),
    Nested(SupervisedSupervisor),
}

struct Root {
    sup: Option<Supervisor>,
    /// Its supervisor instance in [`crate::world::State::sups`].
    inst: usize,
    sys: usize,
    /// Declared child paths, with the declared child count of nested slots.
    paths: Vec<(String, usize)>,
    slots: Vec<Slot>,
    /// Stop times stay inside every shutdown timeout, so reverse order is
    /// required (a missed timeout signals the remaining siblings early).
    ordered_ok: bool,
    done: bool,
    /// A stop or shutdown was already requested (a short `shutdown` that
    /// timed out signals every remaining child at once): no order check.
    closing: bool,
    /// For TLA+ trace export: strategy, budget and child restart modes, set
    /// only for flat trees whose children were all declared.
    #[allow(dead_code)]
    model: Option<(SupervisorStrategy, usize, Vec<RestartMode>)>,
}

/// Admission order of standalone managed actors and supervisor roots.
#[derive(Clone, Copy)]
enum Unit {
    Actor(usize),
    Root(usize),
}

struct LinkRec {
    a: ActorRef<Worker>,
    b: ActorRef<Worker>,
    at: u64,
    trap_a: bool,
    trap_b: bool,
    unlinked: bool,
    /// The `start_link` that made it (`a` the parent, `b` the child): its
    /// record in [`crate::world::State::starts`].
    start: Option<usize>,
}

/// A start's waiter task: the answer and, for `start_monitor`, its monitor.
type Waiter = JoinHandle<()>;

/// What a start verb returned in the call: the committed child and, unless
/// the wait was abandoned in the call or the verb never waits, the wait
/// itself: its answer, or `None` if it abandoned the wait later.
type Launched = (
    ActorRef<Worker>,
    Option<
        std::pin::Pin<
            Box<dyn std::future::Future<Output = (Option<StartAns>, Option<MonitorRef>)> + Send>,
        >,
    >,
);

type Reply = (u64, u64, Duration, Result<u64, ActorError>);

struct Driver {
    world: Arc<World>,
    seed: u64,
    op: u64,
    nonce: u64,
    lane: u64,
    systems: Vec<Sys>,
    actors: Vec<Standalone>,
    roots: Vec<Root>,
    units: Vec<(usize, Unit)>,
    /// Live timers with their index in [`crate::world::State::timers`].
    timers: Vec<(TimerHandle, usize)>,
    pending: Vec<JoinHandle<Reply>>,
    links: Vec<LinkRec>,
    /// S8: start_link children of managed parents, owned by the parent's
    /// scope (child -> parent).
    owners: HashMap<ActorId, ActorId>,
    /// Trap flag set by the driver and the op index of its last change.
    traps: HashMap<ActorId, (bool, u64)>,
    /// Tick at which `settle_supervisors` last found every tree settled:
    /// V1, V2 and V5 judge the restarts required up to it.
    settled_at: Option<u64>,
    handles: HashMap<ActorId, ChildHandle>,
    first_exit: HashMap<ActorId, ExitReason>,
    /// Reason of a driver `Op::Stop` that reached a live actor (X8).
    requested: HashMap<ActorId, ExitReason>,
    /// Total handler sleep ever sent: a fence may wait behind all of it.
    queued_sleep: Duration,
    /// Driver unlinks, for the X5 unlink oracle.
    unlinks: Vec<UnlinkRec>,
    /// `Fx` requests in their own tasks; a deferred one may wait until its
    /// owner exits, so they are collected after teardown.
    fx_pending: Vec<JoinHandle<FxReply>>,
    fx_timers: Vec<TimerHandle>,
    /// Waiting starts, collected at the next fence (their answers come at
    /// readiness, or after the child's publication).
    waiters: Vec<Waiter>,
    /// Starts whose answers were checked against their plans.
    answer_checked: std::collections::HashSet<usize>,
    /// Starts with an X8 violation reported (checked no further).
    x8_reported: std::collections::HashSet<usize>,
    /// Abandoned `start_monitor`s whose parent answered a fence after the
    /// child's publication: their `Down` is owed by then.
    down_fenced: std::collections::HashSet<usize>,
    /// Applied start failures: the first fence of the parent after the
    /// answer (alive, op).
    applied_fence: HashMap<usize, (bool, u64)>,
    /// Every `trap_exit` the driver planned: (actor, on, op).
    trap_log: Vec<(ActorId, bool, u64)>,
    /// Instances of refused starts (nothing of them may ever run).
    refused: Vec<usize>,
}

/// nonce, timeout (None: unbounded), elapsed, outcome.
type FxReply = (u64, Option<u64>, Duration, Result<u64, ActorError>);

/// `a.unlink(b)` by the driver while both were running.
struct UnlinkRec {
    a: ActorRef<Worker>,
    b: ActorRef<Worker>,
    /// Op index (a later `LinkRec` for the pair re-links it).
    at: u64,
}

/// Run one scenario in the current simulated world; panics with the first
/// violated oracle.
pub async fn run_body(scenario: Scenario, seed: u64) {
    run_body_reporting(scenario, seed, None).await
}

/// [`run_body`], leaving the run's [`Report`] in `report`.
pub async fn run_body_reporting(
    scenario: Scenario,
    seed: u64,
    report: Option<Arc<std::sync::Mutex<Report>>>,
) {
    let set = |f: &dyn Fn(&mut Report)| {
        if let Some(r) = &report {
            f(&mut r.lock().unwrap_or_else(|p| p.into_inner()));
        }
    };
    set(&|r| *r = Report::default());
    // The lifecycle trace is process-wide: one run records at a time.
    let _evidence = crate::evidence::begin();
    let world = World::new();
    world.add_caller(crate::fault::task());
    // A user subscriber is user code (P1): it panics while `TRACING` is armed.
    let _subscriber = tracing::subscriber::set_default(crate::fault::Subscriber {
        world: world.clone(),
    });
    let baseline = sim::stats().tasks;
    let mut driver = Driver::new(world.clone(), seed);
    if std::env::var_os("SPAWNED_FUZZ_WATCH").is_some() {
        // Debugging aid (changes the schedule): report progress while the
        // driver is blocked.
        drop(rt::spawn(async {
            let mut last = 0;
            loop {
                let stats = sim::stats();
                if stats.steps >= last + 200_000 {
                    last = stats.steps;
                    eprintln!(
                        "[watch] {:?} poll {} tasks {} ready {}",
                        stats.now, stats.steps, stats.tasks, stats.ready
                    );
                }
                sim::yield_now().await;
            }
        }));
    }
    for step in scenario.ops.iter().take(MAX_OPS) {
        driver.op += 1;
        driver.world.lock().op = driver.op;
        trace(|| format!("op {}: {step:?}", driver.op));
        match step {
            Step::Op(op) => driver.apply(op).await,
            Step::Fault(fault) => driver.fault(*fault).await,
        }
    }
    trace(|| "teardown".into());
    driver.teardown().await;
    trace(|| "leak checks".into());
    drop(driver);
    startup_checks(&world).await;
    // Published exit reasons, then release the handles before leak checks.
    {
        let mut s = world.lock();
        for inst in &mut s.insts {
            if let Some(handle) = inst.handle.take() {
                inst.reason = handle.exit_reason();
                inst.cleanup_failure = handle.cleanup_failure();
            }
        }
    }
    // Faults stop here: the probes below run user code of their own.
    world.arm(0);
    leaks(&world, baseline).await;
    monitor_release_probe(&world).await;
    payload_checks(&world);
    budget_checks(&world);
    crate::oracles::check(&world);
    let sites = world.sites();
    set(&|r| r.sites = sites);
    let violations = std::mem::take(&mut world.lock().violations);
    for v in &violations {
        trace(|| format!("violation {}: {}", v.kind, v.detail));
    }
    if let Some(first) = violations.first() {
        let details: Vec<String> = violations
            .iter()
            .map(|v| format!("{}: {}", v.kind, v.detail))
            .collect();
        set(&|r| r.details = details.clone());
        panic!("spawned-fuzz oracle: {}", first.kind);
    }
}

/// `SPAWNED_FUZZ_TRACE=1`: print driver progress with virtual time and polls.
fn trace(what: impl FnOnce() -> String) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("SPAWNED_FUZZ_TRACE").is_some()) {
        let stats = sim::stats();
        eprintln!("[{:?} poll {}] {}", stats.now, stats.steps, what());
    }
}

/// After teardown: every worker state dropped, no registration left, and
/// the simulator's task table back to where the run began.
async fn leaks(world: &World, baseline: usize) {
    let starts = start_prefix(world);
    let clean = |w: &World| {
        let live = w.lock().live_total;
        let names = registry::registered()
            .into_iter()
            .filter(|n| n.starts_with(REGISTERED_PREFIX) || n.starts_with(&starts))
            .count();
        (live, names, sim::stats().tasks)
    };
    // Yield first (cleanup that is merely scheduled), then let virtual time
    // pass: a dropped system's shutdown runs with a 5 s grace and hooks sleep
    // up to 2.75 s each. LEAK_WAIT bounds the virtual time allowed.
    let start = now();
    let mut i = 0u64;
    while now() - start < LEAK_WAIT {
        let (live, names, tasks) = clean(world);
        if live == 0 && names == 0 && tasks <= baseline {
            trace(|| format!("released after {:?}", now() - start));
            return;
        }
        i += 1;
        if i.is_multiple_of(100) {
            rt::sleep(Duration::from_millis(100)).await;
        } else {
            sim::yield_now().await;
        }
    }
    let (live, names, tasks) = clean(world);
    if live != 0 {
        world.violate(
            "M5/S3: worker state not released after shutdown",
            format!("{live} live"),
        );
    }
    if names != 0 {
        world.violate(
            "S5: registration left after shutdown",
            format!("{names} names"),
        );
    }
    if tasks > baseline {
        world.violate(
            "S3: simulated tasks left after shutdown",
            format!("{tasks} tasks, {baseline} at start"),
        );
    }
}

/// A bare actor for [`monitor_release_probe`].
struct Probe;
impl Actor for Probe {}
impl Handler<Down> for Probe {
    async fn handle(&mut self, _: Down, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        reply.reply(());
    }
}

/// Wait (bounded, in virtual time) until at most `tasks` simulated tasks are
/// left; the count reached.
async fn settle_tasks(tasks: usize) -> usize {
    let start = now();
    let mut i = 0u64;
    while sim::stats().tasks > tasks && now() - start < Duration::from_secs(1) {
        i += 1;
        if i.is_multiple_of(100) {
            rt::sleep(Duration::from_millis(10)).await;
        } else {
            sim::yield_now().await;
        }
    }
    sim::stats().tasks
}

/// L7 (bug 17): an exiting observer cancels its outgoing monitor waiters
/// before its exit is published, so none outlives it while the target lives
/// on. Run after the leak checks, in the emptied world, where nothing else
/// spawns or ends tasks: the observer's exit must take the task count back
/// to what it was before the observer existed.
async fn monitor_release_probe(world: &World) {
    if !world.lock().violations.is_empty() {
        return;
    }
    let target = Probe.spawn();
    rt::sleep(Duration::from_millis(10)).await;
    let alone = sim::stats().tasks;
    let observer = Probe.spawn();
    observer.context().monitor(&target.child_handle());
    observer.child_handle().stop();
    if rt::timeout(LONG, observer.wait_exit()).await.is_err() {
        world.violate("L3: an actor did not exit after stop", "probe".into());
        return;
    }
    let left = settle_tasks(alone).await;
    if left > alone {
        world.violate(
            "L7: an exited observer's monitor waiter outlived it",
            format!("{left} tasks, {alone} before the observer, target alive"),
        );
    }
    target.child_handle().stop();
    let _ = rt::timeout(LONG, target.wait_exit()).await;
}

fn restart_mode(v: u8) -> RestartMode {
    match v % 3 {
        0 => RestartMode::Permanent,
        1 => RestartMode::Transient,
        _ => RestartMode::Temporary,
    }
}

fn config(p: &Policy, seed: u64) -> SupervisorConfig {
    let initial = Duration::from_millis(p.backoff as u64);
    SupervisorConfig::default()
        .strategy(match p.strategy % 3 {
            0 => SupervisorStrategy::OneForOne,
            1 => SupervisorStrategy::OneForAll,
            _ => SupervisorStrategy::RestForOne,
        })
        .max_restarts((p.max_restarts % 7) as usize)
        // At least 50 ms, so a fast restart loop exhausts the budget
        // instead of restarting forever as virtual time creeps.
        .restart_window(Duration::from_millis(50 + 2 * p.window as u64))
        .backoff(
            Backoff::default()
                .initial(initial)
                .maximum(initial * 4)
                .stable_after(Duration::from_millis(10 * p.stable as u64 + 1))
                .jitter(p.jitter)
                // Never the default (wall-clock) jitter seed.
                .seed(seed),
        )
}

fn cfg_strategy(p: &Policy) -> SupervisorStrategy {
    config(p, 0).strategy
}

fn new_sup_inst(world: &World, root: usize, cfg: &SupervisorConfig) -> usize {
    let mut s = world.lock();
    s.sups.push(SupInst {
        root,
        max_restarts: cfg.max_restarts,
        window: cfg.restart_window,
        cohort: !matches!(cfg.strategy, SupervisorStrategy::OneForOne),
        strategy: cfg.strategy,
        backoff: cfg.backoff.clone(),
        flat: false,
        children: 0,
        trace: 0,
        call: None,
        closed_at: None,
        settled: None,
        failure: None,
    });
    s.sups.len() - 1
}

fn worker_spec(
    world: Arc<World>,
    inst: usize,
    path: String,
    def: WorkerDef,
    group: &ExecutionGroup,
) -> ChildSpec<Worker> {
    let mode = restart_mode(def.restart);
    let name = path.clone();
    // `ChildSpec::options` (unified start 9): a start-time name registered
    // with each generation and released at each death (S9), an
    // `init_timeout` racing the attempt's deadline, a label.
    let opts = def.options.0;
    let start_name = (opts & 1 != 0).then(|| format!("{}{path}", start_prefix(&world)));
    let mut options = StartOptions::<Worker>::new();
    if let Some(n) = &start_name {
        options = options.name(Name::from_string(n.clone()));
    }
    if opts & 2 != 0 {
        let ms = 10 + 15 * ((opts as u64 >> 2) % 16);
        options = options.init_timeout(Duration::from_millis(ms));
    }
    if opts & 64 != 0 {
        options = options.label("fz-label");
    }
    ChildSpec::new(name, group, move |fctx: FactoryContext| {
        let start_name = start_name.clone();
        let world = world.clone();
        let path = path.clone();
        async move {
            let call = factory_call(&world, inst, &path, mode);
            let bit = 1u8 << (fctx.generation() % 8);
            if def.fail_mask & bit != 0 {
                factory_outcome(&world, call, Outcome::Error);
                return Err("fuzz: injected factory error".to_string());
            }
            if def.panic_mask & bit != 0 {
                factory_outcome(&world, call, Outcome::Panic);
                panic!("fuzz: injected factory panic");
            }
            // Unified start 9: a factory `Ignore` is the child's `ignore`.
            if def.ignore_mask.0 & bit != 0 {
                factory_outcome(&world, call, Outcome::Ignore);
                return Ok(ChildStart::Ignore);
            }
            let hooks = if def.hook_mask & bit != 0 {
                def.hooks
            } else {
                Hooks::default()
            };
            let worker = Worker::new(&world, Some(path), hooks);
            world.lock().insts[worker.instance()].name = start_name;
            Worker::arm(&world, worker.instance());
            factory_outcome(&world, call, Outcome::Instance(worker.instance()));
            Ok(ChildStart::Actor(worker))
        }
    })
    .options(options)
    .restart(mode)
    .startup_timeout(Duration::from_millis(limit_ms(def.startup_timeout)))
    .shutdown_timeout(Duration::from_millis(limit_ms(def.shutdown_timeout)))
}

/// A supervisor's lifecycle trace id, registered for [`crate::evidence`]
/// (0 without the `lifecycle-trace` feature).
fn sup_trace(builder: &SupervisorBuilder) -> u64 {
    #[cfg(feature = "lifecycle-trace")]
    {
        let id = builder.trace_id();
        crate::evidence::register(id);
        id
    }
    #[cfg(not(feature = "lifecycle-trace"))]
    {
        let _ = builder;
        0
    }
}

/// Shutdown order is checked only when every stop fits its timeout.
fn worker_stops_in_time(def: &WorkerDef) -> bool {
    def.hooks.stopped_sleep_ms() < limit_ms(def.shutdown_timeout)
}

impl Driver {
    fn new(world: Arc<World>, seed: u64) -> Self {
        let mut driver = Self {
            world,
            seed,
            op: 0,
            nonce: 0,
            lane: 1_000_000,
            systems: Vec::new(),
            actors: Vec::new(),
            roots: Vec::new(),
            units: Vec::new(),
            timers: Vec::new(),
            pending: Vec::new(),
            links: Vec::new(),
            owners: HashMap::new(),
            traps: HashMap::new(),
            settled_at: None,
            handles: HashMap::new(),
            first_exit: HashMap::new(),
            requested: HashMap::new(),
            queued_sleep: Duration::ZERO,
            unlinks: Vec::new(),
            fx_pending: Vec::new(),
            fx_timers: Vec::new(),
            waiters: Vec::new(),
            answer_checked: std::collections::HashSet::new(),
            x8_reported: std::collections::HashSet::new(),
            down_fenced: std::collections::HashSet::new(),
            applied_fence: HashMap::new(),
            trap_log: Vec::new(),
            refused: Vec::new(),
        };
        driver.new_system();
        driver
    }

    fn violate(&self, kind: &'static str, detail: String) {
        self.world.violate(kind, detail);
    }

    fn next_nonce(&mut self) -> u64 {
        self.nonce += 1;
        self.nonce
    }

    fn new_system(&mut self) {
        if self.systems.len() >= MAX_SYSTEMS {
            return;
        }
        let i = self.systems.len();
        let Ok(system) = ActorSystem::new() else {
            self.violate("S1: ActorSystem::new failed", String::new());
            return;
        };
        // Its shutdown coordinator's events are drained and swept too.
        #[cfg(feature = "lifecycle-trace")]
        crate::evidence::register(system.trace_id());
        let groups = (0..2)
            .filter_map(|j| system.async_group(format!("fz-s{i}-g{j}"), 1 + j).ok())
            .collect();
        self.systems.push(Sys {
            system: Some(system),
            groups,
            shut: false,
        });
    }

    fn all_groups(&self) -> Vec<(usize, ExecutionGroup)> {
        self.systems
            .iter()
            .enumerate()
            .flat_map(|(i, s)| s.groups.iter().map(move |g| (i, g.clone())))
            .collect()
    }

    /// Every actor an operand can name: standalone actors (alive or not),
    /// then the current generation of each supervised worker.
    fn targets(&mut self) -> Vec<ActorRef<Worker>> {
        let mut out: Vec<ActorRef<Worker>> = self.actors.iter().map(|a| a.aref.clone()).collect();
        for root in &self.roots {
            for slot in &root.slots {
                if let Slot::Worker(child) = slot {
                    out.extend(child.current().ok());
                }
            }
        }
        let nested: Vec<SupervisedChild<Worker>> =
            self.world.lock().nested.values().cloned().collect();
        out.extend(nested.iter().filter_map(|c| c.current().ok()));
        for a in &out {
            self.handles
                .entry(a.id())
                .or_insert_with(|| a.child_handle());
        }
        self.mark_published(&out);
        out
    }

    /// Generations `current()` returned were published, so ready (V4).
    fn mark_published(&self, refs: &[ActorRef<Worker>]) {
        let mut s = self.world.lock();
        for a in refs {
            if let Some(i) = s.instance_of(a.id()) {
                if s.insts[i].slot.is_some() {
                    s.insts[i].published = true;
                }
            }
        }
    }

    fn cancel_timer(&mut self, i: usize) {
        let (timer, id) = self.timers.remove(i);
        timer.cancellation_token.cancel();
        let mut s = self.world.lock();
        let rec = &mut s.timers[id];
        rec.cancelled.get_or_insert(now());
    }

    /// The driver closed root `root` (stop, shutdown or its system's).
    fn closing(&self, root: usize) {
        let inst = self.roots[root].inst;
        let mut s = self.world.lock();
        s.sups[inst].closed_at.get_or_insert(now());
    }

    fn pick(&mut self, index: u8) -> Option<ActorRef<Worker>> {
        let targets = self.targets();
        (!targets.is_empty()).then(|| targets[index as usize % targets.len()].clone())
    }

    fn may_stop(&self, id: ActorId) {
        self.world.lock().stoppable(id);
    }

    /// A stop cause that may reach `id` as a signal (`State::signalled`).
    fn may_signal(&self, id: ActorId) {
        self.world.lock().signal(id);
    }

    /// Resolve a command's operands against the current population.
    fn act(&mut self, cmd: Cmd, to: &ActorRef<Worker>) -> Act {
        match cmd {
            Cmd::Noop => Act::Noop,
            Cmd::Panic => {
                self.may_stop(to.id());
                Act::Panic
            }
            Cmd::Sleep(v) => {
                let d = Duration::from_millis(20 * v as u64);
                self.queued_sleep += d;
                Act::Sleep(d)
            }
            Cmd::StopSelf(r) => {
                self.may_stop(to.id());
                Act::StopSelf(reason(r))
            }
            Cmd::Note(i) => match self.pick(i) {
                Some(peer) => Act::Note(peer.recipient()),
                None => Act::Noop,
            },
            Cmd::Link(i) => match self.pick(i) {
                Some(peer) => Act::Link(peer.child_handle()),
                None => Act::Noop,
            },
            Cmd::Unlink(i) => match self.pick(i) {
                Some(peer) => Act::Unlink(peer.child_handle()),
                None => Act::Noop,
            },
            Cmd::Monitor(i) => match self.pick(i) {
                Some(peer) if self.world.lock().monitors.len() < MAX_MONITORS => {
                    Act::Monitor(peer.child_handle())
                }
                _ => Act::Noop,
            },
            Cmd::Trap(on) => Act::Trap(on),
            Cmd::Helper(v) => Act::Helper(v),
            Cmd::Register(v) => Act::Register(format!("{REGISTERED_PREFIX}{}", v % 4)),
            Cmd::Stop(i, r) => match self.pick(i) {
                Some(peer) => {
                    self.may_stop(peer.id());
                    Act::Stop(peer.child_handle(), reason(r))
                }
                None => Act::Noop,
            },
        }
    }

    /// `deferred`: the handler deferred this reply (or was refused a credit
    /// for it), so `ReplyDropped` (a dropped token) and `Overloaded` are
    /// valid answers too (R6).
    fn check_reply(
        &self,
        nonce: u64,
        timeout_ms: u64,
        elapsed: Duration,
        reply: Result<u64, ActorError>,
        deferred: bool,
    ) {
        match reply {
            Ok(n) => {
                if n != nonce {
                    self.violate(
                        "R2: a reply reached the wrong request",
                        format!("{n} for {nonce}"),
                    );
                }
                if !self.world.lock().handled.contains_key(&nonce) {
                    self.violate(
                        "R1: Ok reply without the handler running",
                        format!("{nonce}"),
                    );
                }
            }
            Err(ActorError::RequestTimeout) => {
                if elapsed < Duration::from_millis(timeout_ms) {
                    self.violate(
                        "R3: request timed out before its timeout",
                        format!("{elapsed:?} < {timeout_ms} ms"),
                    );
                }
            }
            // Answered at the death point, or sent after it (0.8: NoProc).
            Err(ActorError::ActorStopped(_) | ActorError::NoProc) => {}
            Err(ActorError::ReplyDropped | ActorError::Overloaded) if deferred => {}
            #[allow(unreachable_patterns)]
            Err(other) => self.violate("R1: unexpected request error", format!("{other}")),
        }
    }

    async fn collect_pending(&mut self) {
        for handle in std::mem::take(&mut self.pending) {
            match rt::timeout(LONG * 2, handle).await {
                Ok(Ok((nonce, ms, elapsed, reply))) => {
                    self.check_reply(nonce, ms, elapsed, reply, false)
                }
                Ok(Err(e)) => self.violate("R1: a request task failed", format!("{e}")),
                Err(_) => self.violate("R1: a request never resolved", String::new()),
            }
        }
    }

    async fn apply(&mut self, op: &Op) {
        match *op {
            Op::Spawn { how, hooks } => self.spawn(how, hooks),
            Op::Send {
                to,
                cmd,
                via_recipient,
            } => {
                let Some(aref) = self.pick(to) else { return };
                let act = self.act(cmd, &aref);
                let msg = Do {
                    nonce: self.next_nonce(),
                    lane: 0,
                    timer: None,
                    act,
                };
                let _ = if via_recipient {
                    aref.recipient::<Do>().send(msg)
                } else {
                    aref.send(msg)
                };
            }
            Op::Request {
                to,
                cmd,
                timeout,
                detached,
            } => {
                let Some(aref) = self.pick(to) else { return };
                let act = self.act(cmd, &aref);
                let nonce = self.next_nonce();
                let lane = if detached {
                    self.lane += 1;
                    self.lane
                } else {
                    0
                };
                let ms = timeout.map_or(5_000, |t| t as u64);
                let msg = Do {
                    nonce,
                    lane,
                    timer: None,
                    act,
                };
                let world = self.world.clone();
                let request = async move {
                    // The caller's context, from its first poll.
                    world.add_caller(crate::fault::task());
                    let start = now();
                    let reply = match timeout {
                        Some(_) => {
                            aref.request_with_timeout(msg, Duration::from_millis(ms))
                                .await
                        }
                        None => aref.request(msg).await,
                    };
                    (nonce, ms, now() - start, reply)
                };
                if detached {
                    if self.pending.len() >= MAX_PENDING {
                        self.collect_pending().await;
                    }
                    self.pending.push(rt::spawn(request));
                } else {
                    let (nonce, ms, elapsed, reply) = request.await;
                    self.check_reply(nonce, ms, elapsed, reply, false);
                }
            }
            Op::Link { a, b } => {
                let (Some(pa), Some(pb)) = (self.pick(a), self.pick(b)) else {
                    return;
                };
                self.may_signal(pa.id());
                self.may_signal(pb.id());
                // A context whose actor already exited, or whose exit began,
                // cannot link (0.8, as in OTP: an exiting process cannot call
                // link): the call is inert, so nothing is predicted for the
                // pair. (`exit_pending` also counts a queued parent exit, which
                // does not make the link inert: the check is then skipped,
                // conservatively.)
                let linker_exited =
                    pa.child_handle().exit_reason().is_some() || pa.context().exit_pending();
                pa.context().link(&pb.child_handle());
                let trap = |d: &Self, id| d.traps.get(&id).is_some_and(|t| t.0);
                self.links.push(LinkRec {
                    trap_a: trap(self, pa.id()),
                    trap_b: trap(self, pb.id()),
                    a: pa,
                    b: pb,
                    at: self.op,
                    unlinked: linker_exited,
                    start: None,
                });
            }
            Op::Unlink { a, b } => {
                let (Some(pa), Some(pb)) = (self.pick(a), self.pick(b)) else {
                    return;
                };
                // Both running and not yet stopping: no Exit between them can
                // be in flight, so none may arrive after this (X5).
                let running = |d: &Self, r: &ActorRef<Worker>| {
                    let s = d.world.lock();
                    r.child_handle().is_alive()
                        && s.instance_of(r.id()).is_some_and(|i| {
                            let x = &s.insts[i];
                            x.started_end.is_some() && x.stopped_begin.is_none()
                        })
                };
                if pa.id() != pb.id() && running(self, &pa) && running(self, &pb) {
                    self.unlinks.push(UnlinkRec {
                        a: pa.clone(),
                        b: pb.clone(),
                        at: self.op,
                    });
                }
                pa.context().unlink(&pb.child_handle());
                for l in &mut self.links {
                    let ids = (l.a.id(), l.b.id());
                    if ids == (pa.id(), pb.id()) || ids == (pb.id(), pa.id()) {
                        l.unlinked = true;
                    }
                }
            }
            Op::Monitor { watcher, target } => {
                let (Some(w), Some(t)) = (self.pick(watcher), self.pick(target)) else {
                    return;
                };
                if self.world.lock().monitors.len() >= MAX_MONITORS {
                    return;
                }
                let mref = w.context().monitor(&t.child_handle());
                self.world.lock().monitors.push(crate::world::MonRec {
                    watcher: w.id(),
                    target: t.child_handle(),
                    mref,
                    demonitored: false,
                    outside: true,
                });
            }
            Op::Demonitor { which } => {
                let record = {
                    let s = self.world.lock();
                    (!s.monitors.is_empty()).then(|| {
                        (
                            which as usize % s.monitors.len(),
                            s.monitors[which as usize % s.monitors.len()].clone(),
                        )
                    })
                };
                let Some((index, m)) = record else { return };
                let watcher = self.targets().into_iter().find(|a| a.id() == m.watcher);
                if let Some(w) = watcher {
                    w.context().demonitor(m.mref);
                    self.world.lock().monitors[index].demonitored = true;
                }
            }
            Op::TrapExit { who, on } => {
                let Some(aref) = self.pick(who) else { return };
                // On an exited actor the call is inert: the flag a signal
                // saw is still the recorded one, so it is not overwritten.
                // On one whose exit began it may or may not decide a later
                // signal (one that arrives during `stopped()`), so L4 no
                // longer knows which flag that signal saw: the call records
                // the flag as unknown (`None`) until a later known value
                // replaces it. The run is cooperative, so nothing runs
                // between these checks and the call.
                if aref.child_handle().exit_reason().is_some() {
                    aref.context().trap_exit(on);
                    return;
                }
                let pending = aref.context().exit_pending();
                // A `started()` that sets the flag itself (`InitHooks::trap`)
                // and has not run yet overrides this call later: the flag is
                // then not the driver's to know.
                let standalone = self
                    .actors
                    .iter()
                    .find(|a| a.aref.id() == aref.id())
                    .map(|a| a.instance);
                let racing = {
                    let s = self.world.lock();
                    standalone
                        .or_else(|| s.instance_of(aref.id()))
                        .is_some_and(|i| s.insts[i].started_end.is_none() && s.insts[i].init_trap)
                };
                if racing {
                    self.world.lock().uncertain.insert(aref.id());
                }
                aref.context().trap_exit(on);
                {
                    let mut s = self.world.lock();
                    let tick = s.tick();
                    s.trap_flag
                        .insert(aref.id(), ((!pending).then_some(on), tick));
                }
                self.traps.insert(aref.id(), (on, self.op));
                self.trap_log.push((aref.id(), on, self.op));
            }
            Op::Stop { who, reason: r } => {
                let Some(aref) = self.pick(who) else { return };
                // An administrative stop, not a signal: it cannot replace a
                // panic's reason (L4).
                self.may_stop(aref.id());
                let handle = aref.child_handle();
                if handle.is_alive() {
                    self.requested.entry(aref.id()).or_insert(reason(r));
                }
                match r {
                    Reason::Normal => handle.stop(),
                    Reason::Shutdown => handle.stop_with_reason(ExitReason::Shutdown(None)),
                    r => handle.stop_with_reason(reason(r)),
                }
            }
            Op::Timer {
                to,
                ms,
                cmd,
                interval,
            } => {
                if self.timers.len() >= MAX_TIMERS {
                    return;
                }
                let Some(aref) = self.pick(to) else { return };
                // A repeating sleep would queue unbounded work (one tick per
                // millisecond, each sleeping seconds): fences could never
                // catch up. One-shot timers may sleep.
                // Nor do repeating links, monitors or registrations: they
                // would grow the harness's tables by one per millisecond.
                let cmd = match cmd {
                    Cmd::Sleep(_)
                    | Cmd::Monitor(_)
                    | Cmd::Link(_)
                    | Cmd::Unlink(_)
                    | Cmd::Register(_)
                    | Cmd::Helper(_)
                        if interval =>
                    {
                        Cmd::Noop
                    }
                    cmd => cmd,
                };
                let act = self.act(cmd, &aref);
                let period = Duration::from_millis(1 + ms as u64 % 5_000);
                let id = {
                    let mut s = self.world.lock();
                    s.timers.push(TimerRec {
                        created: now(),
                        period,
                        interval,
                        cancelled: None,
                        handled: 0,
                        target: aref.child_handle(),
                        clones: 0,
                    });
                    s.timers.len() - 1
                };
                let msg = Do {
                    nonce: 0,
                    lane: 0,
                    timer: Some(TimerTag {
                        world: self.world.clone(),
                        index: id,
                    }),
                    act,
                };
                let timer = if interval {
                    send_interval(period, aref.context(), msg)
                } else {
                    send_after(period, aref.context(), msg)
                };
                self.timers.push((timer, id));
            }
            Op::CancelTimer { which } => {
                if !self.timers.is_empty() {
                    let i = which as usize % self.timers.len();
                    self.cancel_timer(i);
                }
            }
            Op::Advance { ms } => rt::sleep(Duration::from_millis(ms as u64 % 5_000)).await,
            Op::Yield { n } => {
                for _ in 0..n % 64 {
                    sim::yield_now().await;
                }
            }
            Op::Supervisor(ref spec) => self.supervisor(spec).await,
            Op::CrashChild { sup, child, how } => self.crash_child(sup, child, how),
            Op::StopSupervisor { sup, mode, ms } => self.stop_supervisor(sup, mode, ms).await,
            Op::NewSystem => self.new_system(),
            Op::ShutdownSystem { sys, mode, ms } => self.shutdown_system(sys, mode, ms).await,
            Op::DropSystem { sys } => {
                if self.systems.is_empty() {
                    return;
                }
                let i = sys as usize % self.systems.len();
                if self.systems[i].system.take().is_some() {
                    self.system_stopping(i);
                }
            }
            Op::DropReply { to, cmd } => {
                let Some(aref) = self.pick(to) else { return };
                let act = self.act(cmd, &aref);
                let msg = Do {
                    nonce: self.next_nonce(),
                    lane: 0,
                    timer: None,
                    act,
                };
                drop(aref.send_request(msg, spawned_concurrency::DEFAULT_REQUEST_TIMEOUT));
            }
            Op::WaitGeneration { sup, child, ms } => self.wait_generation(sup, child, ms).await,
            Op::Fence => {
                if self.quiesce().await {
                    self.eventual().await;
                }
                self.collect_fx(false).await;
            }
        }
    }

    /// A standalone start (unified start, design 16.4): any verb, placement,
    /// name, init timeout and abandonment. Stage 1 runs in the call, so the
    /// commit's checks run here; a waiting start's answer is collected by a
    /// task of its own and checked at the next fence.
    fn spawn(&mut self, how: SpawnHow, hooks: Hooks) {
        let SpawnHow::Start {
            verb,
            placement,
            parent,
            name,
            init_timeout,
            abandon,
        } = how;
        if self.actors.len() >= MAX_ACTORS {
            return;
        }
        let needs_parent =
            matches!(verb, Verb::Link | Verb::Monitor) || placement == Placement::SameAsParent;
        let parent = if needs_parent {
            match parent {
                Parent::Standalone(i) => (!self.actors.is_empty())
                    .then(|| self.actors[i as usize % self.actors.len()].aref.clone()),
                Parent::Any(i) => self.pick(i),
            }
        } else {
            None
        };
        // Without a parent: a plain start (the older formats' `Linked` with
        // no actor yet was a bare `spawn`).
        let (verb, placement) = match &parent {
            Some(_) => (verb, placement),
            None => (
                match verb {
                    Verb::Link | Verb::Monitor => Verb::Spawn,
                    v => v,
                },
                match placement {
                    Placement::SameAsParent => Placement::Default,
                    p => p,
                },
            ),
        };
        // The parent's placement and system, read before the start.
        let standalone_parent = parent
            .as_ref()
            .and_then(|p| self.actors.iter().find(|a| a.aref.id() == p.id()));
        let parent_inst = standalone_parent.map(|a| a.instance).or_else(|| {
            parent
                .as_ref()
                .and_then(|p| self.world.lock().instance_of(p.id()))
        });
        let parent_placed = parent.as_ref().map(|p| p.info().placement);
        let parent_sys = match standalone_parent {
            Some(a) => a.sys,
            None => parent_placed.as_ref().and_then(system_of),
        };
        let mut options = StartOptions::<Worker>::new();
        let (explicit, explicit_sys) = match placement {
            Placement::Default => (None, None),
            Placement::Group(g) => {
                let groups = self.all_groups();
                if groups.is_empty() {
                    return;
                }
                let (sys, group) = &groups[g as usize % groups.len()];
                options = options.group(group);
                let name = group.name().unwrap_or_default();
                (Some(Placed::Group { name }), Some(*sys))
            }
            Placement::Unmanaged => {
                options = options.backend(Backend::Async);
                (Some(Placed::Async), None)
            }
            Placement::SameAsParent => {
                let p = parent.as_ref().expect("SameAsParent has a parent");
                options = options.placement_of(&p.context());
                (parent_placed.clone(), parent_sys)
            }
        };
        // Design section 4: an explicit placement, else the parent's for a
        // link or a monitor, else unmanaged `Async`. A plain start never
        // inherits.
        let inherits = matches!(verb, Verb::Link | Verb::Monitor);
        let (expected, sys) = match (&explicit, inherits) {
            (Some(p), _) => (p.clone(), explicit_sys),
            (None, true) => (parent_placed.clone().unwrap_or(Placed::Async), parent_sys),
            (None, false) => (Placed::Async, None),
        };
        // S8 (design 4.1): a managed parent's `start_link` child admitted to
        // a group of the parent's system is owned by the parent's scope.
        let owned = verb == Verb::Link && parent_sys.is_some() && sys == parent_sys;
        // An owned child of a supervised generation (or of its owned
        // members) counts under the generation's slot: V3 and V9 then see
        // a generation end only after its owned members (S8).
        let parent_slot = parent_inst.and_then(|i| self.world.lock().insts[i].slot.clone());
        let slot = match (owned, parent_slot) {
            (true, Some(slot)) => Some(format!("{slot}/o{}", self.op)),
            _ => None,
        };
        let name = name.map(|v| format!("{}{}", start_prefix(&self.world), v % 3));
        if let Some(n) = &name {
            options = options.name(Name::from_string(n.clone()));
        }
        let timeout_ms = init_timeout.map(|v| 10 + 15 * v as u64);
        if let Some(ms) = timeout_ms {
            options = options.init_timeout(Duration::from_millis(ms));
        }
        let worker = Worker::new(&self.world, slot.clone(), hooks);
        let instance = worker.instance();
        let starter = worker.with_options(options);
        let abandon = if verb == Verb::Spawn {
            Abandon::Launch
        } else {
            abandon
        };
        let parent_ctx = || {
            parent
                .as_ref()
                .expect("a link or monitor has a parent")
                .context()
        };
        let launched: Result<Launched, StartError> = match verb {
            Verb::Spawn => starter.spawn().map(|a| (a, None)),
            Verb::Start => waiting(starter.start(), abandon, |_| None),
            Verb::Link => waiting(starter.start_link(&parent_ctx()), abandon, |_| None),
            Verb::Monitor => waiting(starter.start_monitor(&parent_ctx()), abandon, |(_, m)| {
                Some(*m)
            }),
        };
        let (aref, wait) = match launched {
            Ok(launched) => launched,
            Err(error) => {
                let owner_closable = owned && slot.is_some();
                self.refused_start(
                    error,
                    instance,
                    verb,
                    parent.as_ref(),
                    sys,
                    owner_closable,
                    name.as_deref(),
                );
                return;
            }
        };
        Worker::arm(&self.world, instance);
        let id = aref.id();
        {
            let mut s = self.world.lock();
            s.insts[instance].committed = Some(id);
            // Its `ready()` is checked after teardown, even if no hook runs.
            s.refs.push((instance, aref.clone()));
            if owned {
                // A committed member only: a refused start owns nothing.
                s.insts[instance].owner = parent_inst;
            }
        }
        {
            let mut s = self.world.lock();
            s.insts[instance].name = name.clone();
            if let Some(n) = &name {
                s.names.insert(id, n.clone());
            }
        }
        if let Some(sys) = sys {
            if self.systems[sys].shut {
                self.violate(
                    "S1: start_on admitted an actor after system shutdown",
                    format!("system {sys}"),
                );
            }
        }
        // S7 (design 4, `InheritedPlacement`): the explicit placement, else
        // the parent's for a link or a monitor, else unmanaged `Async`.
        let placed = aref.info().placement;
        if placed != expected {
            self.violate(
                "S7: a start ran in another placement than its options and verb give",
                format!(
                    "w{instance} {verb:?} {placement:?}: expected {expected:?}, ran {placed:?}"
                ),
            );
        }
        // S9 (design 7, `NameUnique`, `NoOverlapOnReuse`): the name names
        // the new holder from its commit, and no earlier holder's state is
        // still alive (its name is released only after destruction).
        if let Some(n) = &name {
            let now = holder(n);
            if now != Some(id) {
                self.violate(
                    "S9: a committed start-time name does not name its holder",
                    format!("w{instance} {n}: {now:?}"),
                );
            }
            let s = self.world.lock();
            let alive: Vec<usize> = s
                .starts
                .iter()
                .filter(|r| r.name.as_deref() == Some(n) && r.id.is_some())
                .map(|r| r.instance)
                .filter(|&i| s.insts[i].dropped.is_none())
                .collect();
            drop(s);
            if !alive.is_empty() {
                self.violate(
                    "S9: a name was committed while an earlier holder's state was alive",
                    format!("w{instance} {n}: earlier w{alive:?}"),
                );
            }
        }
        let index = {
            let mut s = self.world.lock();
            let parent_settled = parent_inst.is_some_and(|i| s.insts[i].started_end.is_some());
            s.starts.push(StartRec {
                op: self.op,
                verb,
                instance,
                id: Some(id),
                handle: Some(aref.child_handle()),
                parent: parent.as_ref().map(|p| p.child_handle()),
                name,
                timeout_ms,
                waited: wait.is_some(),
                answer: None,
                downs: Vec::new(),
                causes: 0,
                parent_causes: 0,
                parent_settled,
                hooks,
                answer_op: None,
                quiet: None,
                closable: owned && slot.is_some(),
                gate_closed: false,
                parent_began: false,
            });
            s.starts.len() - 1
        };
        // Stop causes the start itself brings.
        if let (Verb::Link, Some(p)) = (verb, &parent) {
            self.may_signal(p.id());
            self.may_signal(id);
            if owned {
                self.owners.insert(id, p.id());
            }
            let trap = |d: &Self, id| d.traps.get(&id).is_some_and(|t| t.0);
            self.links.push(LinkRec {
                trap_a: trap(self, p.id()),
                trap_b: hooks.init.0.trap == Some(true),
                a: p.clone(),
                b: aref.clone(),
                at: self.op,
                unlinked: false,
                start: Some(index),
            });
        }
        if !hooks.starts_ready() {
            self.may_stop(id);
        }
        if timeout_ms.is_some() {
            // The init timer may kill it (row 1).
            self.may_stop(id);
        }
        if let Some(on) = hooks.init.0.trap {
            self.traps.insert(id, (on, self.op));
            self.trap_log.push((id, on, self.op));
        }
        self.handles.insert(id, aref.child_handle());
        if let Some(sys) = sys {
            if self.systems[sys].shut || self.systems[sys].system.is_none() {
                self.may_signal(id);
            }
            self.units.push((sys, Unit::Actor(self.actors.len())));
        }
        {
            let mut s = self.world.lock();
            let causes = s.causes.get(&id).copied().unwrap_or(0);
            let parent_causes = parent
                .as_ref()
                .and_then(|p| s.causes.get(&p.id()).copied())
                .unwrap_or(0);
            s.starts[index].causes = causes;
            s.starts[index].parent_causes = parent_causes;
        }
        if let Some(wait) = wait {
            let world = self.world.clone();
            let child = aref.clone();
            let task = rt::spawn(async move {
                // The caller's context, from its first poll.
                world.add_caller(crate::fault::task());
                let (answer, mref) = wait.await;
                answered(&world, index, &child, answer, mref);
            });
            // Also before its first poll.
            self.world.add_caller(Some(task.id()));
            self.waiters.push(task);
        }
        self.actors.push(Standalone {
            aref,
            instance,
            sys,
        });
    }

    /// A stage-1 refusal (design section 3, `AbortInvisible`): nothing of
    /// the start exists (its prepared state is dropped in the call, no hook
    /// ever runs, its name is not registered), and the refusal has its
    /// cause.
    #[allow(clippy::too_many_arguments)]
    fn refused_start(
        &mut self,
        error: StartError,
        instance: usize,
        verb: Verb,
        parent: Option<&ActorRef<Worker>>,
        sys: Option<usize>,
        owner_closable: bool,
        name: Option<&str>,
    ) {
        self.refused.push(instance);
        if self.world.lock().insts[instance].dropped.is_none() {
            self.violate(
                "L8: a refused start kept its prepared state",
                format!("w{instance} {error:?}"),
            );
        }
        let committed_holder = |d: &Self, n: &str, id: ActorId| {
            d.world
                .lock()
                .starts
                .iter()
                .any(|r| r.name.as_deref() == Some(n) && r.id == Some(id))
        };
        if let Some(n) = name {
            if let Some(h) = holder(n) {
                if !committed_holder(self, n, h) {
                    self.violate(
                        "L8: a refused start's name is registered",
                        format!("w{instance} {n}"),
                    );
                }
            }
        }
        match &error {
            StartError::ParentExited => {
                // Begun: published, pending, or (a stop during the parent's
                // own `started()` cancels its token before any reason is
                // recorded) at least a cause that could have begun it.
                let begun = parent.is_some_and(|p| {
                    p.child_handle().exit_reason().is_some()
                        || p.context().exit_pending()
                        || self.world.lock().may_stop.contains(&p.id())
                });
                if !matches!(verb, Verb::Link | Verb::Monitor) || !begun {
                    self.violate(
                        "X5: ParentExited refused a start whose parent's exit had not begun",
                        format!("w{instance} {verb:?}"),
                    );
                }
            }
            StartError::Closed => {
                let closed = sys
                    .is_some_and(|i| self.systems[i].shut || self.systems[i].system.is_none())
                    || owner_closable;
                if !closed {
                    self.violate(
                        "S7: Closed refused a start into an open placement",
                        format!("w{instance} {verb:?} system {sys:?}"),
                    );
                }
            }
            StartError::AlreadyStarted {
                name: taken,
                existing,
            } => {
                let live = existing.as_ref().is_some_and(|h| {
                    committed_holder(self, taken, h.id()) && h.exit_reason().is_none()
                });
                if name != Some(taken.as_str()) || !live {
                    self.violate(
                        "S9: AlreadyStarted without a live holder of the name",
                        format!(
                            "w{instance} {taken}: {:?}",
                            existing.as_ref().map(|h| (h.id(), h.exit_reason()))
                        ),
                    );
                }
            }
            other => self.violate(
                "L8: an unexpected stage-1 refusal",
                format!("w{instance} {other:?}"),
            ),
        }
    }

    async fn supervisor(&mut self, spec: &SupSpec) {
        if self.roots.len() >= MAX_ROOTS || self.systems.is_empty() {
            return;
        }
        let sys = spec.system as usize % self.systems.len();
        let Some(system) = self.systems[sys].system.as_ref() else {
            return;
        };
        let root = self.roots.len();
        let cfg = config(&spec.policy, self.seed);
        let inst = new_sup_inst(&self.world, root, &cfg);
        let Ok(mut builder) = system.supervisor(cfg) else {
            return;
        };
        self.world.lock().sups[inst].trace = sup_trace(&builder);
        let groups: Vec<ExecutionGroup> = self.all_groups().into_iter().map(|(_, g)| g).collect();
        if groups.is_empty() {
            return;
        }
        let mut paths = Vec::new();
        let mut slots = Vec::new();
        let mut ordered_ok = true;
        let mut modes = Some(Vec::new());
        for (i, def) in spec.children.iter().take(MAX_CHILDREN).enumerate() {
            let path = format!("r{root}/c{i}");
            match def {
                ChildDef::Worker(w) => {
                    ordered_ok &= worker_stops_in_time(w);
                    let group = &groups[w.group as usize % groups.len()];
                    let spec = worker_spec(self.world.clone(), inst, path.clone(), *w, group);
                    if let Ok(child) = builder.add(spec) {
                        slots.push(Slot::Worker(child));
                        self.world.lock().decl.insert(path.clone(), slots.len());
                        paths.push((path, 0));
                        if let Some(m) = &mut modes {
                            m.push(restart_mode(w.restart));
                        }
                    } else {
                        modes = None;
                    }
                }
                ChildDef::Nested {
                    restart,
                    group,
                    policy,
                    children,
                } => {
                    modes = None;
                    let children: Vec<WorkerDef> =
                        children.iter().take(MAX_CHILDREN).copied().collect();
                    // The nested slot's own stop (all its children, in turn)
                    // must fit its 5 s shutdown timeout too.
                    let total: u64 = children.iter().map(|c| c.hooks.stopped_sleep_ms()).sum();
                    ordered_ok &= children.iter().all(worker_stops_in_time) && total < 5_000;
                    let count = children.len();
                    let nested_cfg = config(policy, self.seed);
                    let configure = nested_configure(
                        self.world.clone(),
                        root,
                        inst,
                        path.clone(),
                        restart_mode(*restart),
                        children,
                        groups.clone(),
                        nested_cfg.clone(),
                    );
                    let group = &groups[*group as usize % groups.len()];
                    let spec = SupervisorSpec::new(path.clone(), group, nested_cfg, configure)
                        .restart(restart_mode(*restart));
                    if let Ok(child) = builder.add_supervisor(spec) {
                        slots.push(Slot::Nested(child));
                        self.world.lock().decl.insert(path.clone(), slots.len());
                        paths.push((path, count));
                    }
                }
            }
        }
        let model = modes.filter(|m| !m.is_empty()).map(|m| {
            (
                cfg_strategy(&spec.policy),
                (spec.policy.max_restarts % 7) as usize,
                m,
            )
        });
        self.units.push((sys, Unit::Root(root)));
        trace(|| format!("supervisor r{root}: start"));
        // A tree whose subtree restarts slower than its budget refills
        // retries forever (a legal configuration); cancelling the start
        // future rolls it back (V7) and keeps the run bounded.
        let sup = match rt::timeout(START_LIMIT, builder.start()).await {
            Ok(Ok(sup)) => Some(sup),
            Ok(Err(error)) => {
                self.ignore_completes_start(inst, &error);
                None
            }
            Err(_) => None,
        };
        trace(|| format!("supervisor r{root}: started {}", sup.is_some()));
        {
            let mut s = self.world.lock();
            s.sups[inst].flat = model.is_some() && sup.is_some();
            s.sups[inst].children = paths.len();
        }
        self.roots.push(Root {
            sup,
            inst,
            sys,
            paths,
            slots,
            ordered_ok,
            done: false,
            closing: false,
            model,
        });
        if self.systems[sys].shut {
            self.world.lock().roots_done.resize(self.roots.len(), false);
        }
    }

    /// V7 with `ignore` (unified start 9, "Initial start"): an ignore
    /// completes a child's first start, so a tree's start never fails on
    /// it: not with an `Ignored` cause, and not blamed on a child whose
    /// last attempt was a factory `ChildStart::Ignore` (nothing of it
    /// exists to time out, so no cause applies).
    fn ignore_completes_start(&self, inst: usize, error: &SupervisorError) {
        let SupervisorError::FailedToStartChild { child, cause, .. } = error else {
            return;
        };
        let last = {
            let s = self.world.lock();
            s.calls
                .iter()
                .rev()
                .find(|c| c.inst == inst && c.slot == *child)
                .map(|c| c.outcome)
        };
        let ignored_cause = matches!(**cause, ChildStartError::Start(StartError::Ignored { .. }));
        if ignored_cause || last == Some(Outcome::Ignore) {
            self.violate(
                "V7: a tree's start failed on a child's ignore",
                format!("{child}: {cause} (last attempt {last:?})"),
            );
        }
    }

    fn crash_child(&mut self, sup: u8, child: u8, how: ChildCrash) {
        if self.roots.is_empty() {
            return;
        }
        let root = sup as usize % self.roots.len();
        let prefix = format!("r{root}/");
        let mut workers: Vec<SupervisedChild<Worker>> = Vec::new();
        let mut nested: Vec<SupervisedSupervisor> = Vec::new();
        for slot in &self.roots[root].slots {
            match slot {
                Slot::Worker(c) => workers.push(c.clone()),
                Slot::Nested(n) => nested.push(n.clone()),
            }
        }
        workers.extend(
            self.world
                .lock()
                .nested
                .iter()
                .filter(|(k, _)| k.starts_with(&prefix))
                .map(|(_, c)| c.clone()),
        );
        let total = workers.len() + nested.len();
        if total == 0 {
            return;
        }
        let i = child as usize % total;
        if i >= workers.len() || how == ChildCrash::StopNested {
            if let Some(n) = nested.get(i.saturating_sub(workers.len()) % nested.len().max(1)) {
                if let Ok(s) = n.current() {
                    s.stop();
                }
            }
            return;
        }
        let Ok(aref) = workers[i].current() else {
            return;
        };
        self.mark_published(std::slice::from_ref(&aref));
        if !aref.child_handle().is_alive() {
            self.violate(
                "V4: current() returned a generation that already exited",
                format!("{:?}", workers[i].snapshot().state),
            );
        }
        // The restart oracles tell a child's own exit from its supervisor's
        // stop by these causes.
        self.may_stop(aref.id());
        match how {
            ChildCrash::Panic => {
                let nonce = self.next_nonce();
                let _ = aref.send(Do {
                    nonce,
                    lane: 0,
                    timer: None,
                    act: Act::Panic,
                });
            }
            ChildCrash::Stop(r) => aref.child_handle().stop_with_reason(reason(r)),
            ChildCrash::StopNested => {}
        }
    }

    async fn wait_generation(&mut self, sup: u8, child: u8, ms: u16) {
        if self.roots.is_empty() {
            return;
        }
        let root = sup as usize % self.roots.len();
        let prefix = format!("r{root}/");
        let mut workers: Vec<SupervisedChild<Worker>> = self.roots[root]
            .slots
            .iter()
            .filter_map(|s| match s {
                Slot::Worker(c) => Some(c.clone()),
                Slot::Nested(_) => None,
            })
            .collect();
        workers.extend(
            self.world
                .lock()
                .nested
                .iter()
                .filter(|(k, _)| k.starts_with(&prefix))
                .map(|(_, c)| c.clone()),
        );
        if workers.is_empty() {
            return;
        }
        let c = &workers[child as usize % workers.len()];
        let after = c.snapshot().generation;
        let wait = c.wait_for_generation(after);
        if let Ok(Ok(aref)) = rt::timeout(Duration::from_millis(ms as u64 % 10_000), wait).await {
            let generation = c.snapshot().generation;
            if generation <= after {
                self.violate(
                    "V4: wait_for_generation returned an older generation",
                    format!("{generation} <= {after}"),
                );
            }
            if !aref.child_handle().is_alive() {
                self.violate(
                    "V4: wait_for_generation returned a generation that already exited",
                    String::new(),
                );
            }
        }
    }

    /// Check a supervisor whose shutdown reported complete (V9).
    fn root_done(
        &mut self,
        root: usize,
        children: &[spawned_concurrency::supervision::ChildSnapshot],
    ) {
        for c in children {
            if !matches!(c.state, ChildState::Stopped | ChildState::Failed) {
                self.violate(
                    "V9: a finished supervisor reports a child neither Stopped nor Failed",
                    format!("r{root} {} {:?}", c.name, c.state),
                );
            }
        }
        let prefix = format!("r{root}/");
        let live: i64 = {
            let s = self.world.lock();
            s.live
                .iter()
                .filter(|(k, _)| k.starts_with(&prefix))
                .map(|(_, v)| *v)
                .sum()
        };
        if live != 0 {
            self.violate(
                "V9: a finished supervisor left a live generation",
                format!("r{root}: {live}"),
            );
        }
        self.roots[root].done = true;
        #[cfg(feature = "lifecycle-trace")]
        self.export_trace(root);
        let mut s = self.world.lock();
        if s.roots_done.len() <= root {
            s.roots_done.resize(root + 1, false);
        }
        s.roots_done[root] = true;
    }

    /// Write a finished flat tree's lifecycle trace for
    /// `verification/tla/trace_check.py` (to `SPAWNED_FUZZ_TLA_DIR`).
    #[cfg(feature = "lifecycle-trace")]
    fn export_trace(&self, root: usize) {
        let Some(sup) = &self.roots[root].sup else {
            return;
        };
        let events = crate::evidence::events(sup.trace_id());
        let (Some(dir), Some((strategy, max_restarts, modes))) = (
            std::env::var_os("SPAWNED_FUZZ_TLA_DIR"),
            self.roots[root].model.as_ref(),
        ) else {
            return;
        };
        if !events.iter().any(|e| e.action == "SupJoin") {
            return;
        }
        // Cohorts.tla models only the cohort actions (as cohort_trace.rs).
        let events: Vec<_> = if *strategy == SupervisorStrategy::OneForOne {
            events
        } else {
            events
                .into_iter()
                .filter(|e| {
                    matches!(
                        e.action,
                        "CRequest"
                            | "CSelect"
                            | "CAssign"
                            | "CStop"
                            | "CClean"
                            | "CResume"
                            | "CBegin"
                            | "CReady"
                            | "CJoined"
                            | "CRetire"
                            | "CAck"
                            | "CEnd"
                            | "CInitialReady"
                            | "CClose"
                            | "CDone"
                    )
                })
                .collect()
        };
        let modes: Vec<String> = modes.iter().map(|m| format!("\"{m:?}\"")).collect();
        let events: Vec<String> = events.iter().map(|e| e.to_json()).collect();
        let name = format!("fuzz-{}-r{root}", self.seed);
        let header = match strategy {
            SupervisorStrategy::OneForOne => format!("\"max_restarts\":{max_restarts}"),
            other => format!("\"schema\":\"cohort-v1\",\"strategy\":\"{other:?}\""),
        };
        let json = format!(
            "{{{header},\"name\":\"{name}\",\"n\":{},\"modes\":[{}],\"events\":[\n{}\n]}}\n",
            modes.len(),
            modes.join(","),
            events.join(",\n")
        );
        let dir = std::path::PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join(format!("{name}.json")), json);
    }

    async fn stop_supervisor(&mut self, sup: u8, mode: u8, ms: u16) {
        if self.roots.is_empty() {
            return;
        }
        let root = sup as usize % self.roots.len();
        if self.roots[root].done {
            return;
        }
        let Some(s) = self.roots[root].sup.clone() else {
            return;
        };
        let was_closing = std::mem::replace(&mut self.roots[root].closing, true);
        self.closing(root);
        match mode % 3 {
            0 => s.stop(),
            1 => {
                let report = s.shutdown(Duration::from_millis(ms as u64)).await;
                if report.complete {
                    self.root_done(root, &report.children);
                }
            }
            _ => {
                let settled = self.quiesce().await;
                let running = self.running();
                let report = s.shutdown(LONG).await;
                if !report.complete {
                    self.violate(
                        "V9: supervisor shutdown did not complete",
                        format!("r{root}"),
                    );
                    return;
                }
                self.root_done(root, &report.children);
                if settled && self.roots[root].ordered_ok && !was_closing {
                    self.check_tree_order(root, &running);
                }
            }
        }
    }

    /// Mark a system's actors as stoppable: its shutdown began.
    fn system_stopping(&mut self, sys: usize) {
        for root in 0..self.roots.len() {
            if self.roots[root].sys == sys {
                self.closing(root);
            }
        }
        let ids: Vec<ActorId> = self
            .actors
            .iter()
            .filter(|a| a.sys == Some(sys))
            .map(|a| a.aref.id())
            .collect();
        for id in ids {
            self.may_signal(id);
        }
    }

    async fn shutdown_system(&mut self, sys: u8, mode: u8, ms: u16) {
        if self.systems.is_empty() {
            return;
        }
        let i = sys as usize % self.systems.len();
        let Some(system) = self.systems[i].system.as_ref() else {
            return;
        };
        let _ = system;
        let (settled, running) = if mode % 3 == 2 {
            let settled = self.quiesce().await;
            (settled, self.running())
        } else {
            (false, BTreeSet::new())
        };
        let Some(system) = self.systems[i].system.take() else {
            return;
        };
        self.system_stopping(i);
        let deadline = if mode % 3 == 1 {
            Duration::from_millis(ms as u64)
        } else {
            LONG
        };
        let report = system.shutdown(deadline).await;
        self.systems[i].system = Some(system);
        self.systems[i].shut = true;
        if mode % 3 != 1 && !report.complete {
            self.violate(
                "S2: system shutdown did not complete",
                format!("system {i}"),
            );
        }
        if report.complete {
            self.system_done(i, &report);
            if settled
                && self
                    .roots
                    .iter()
                    .filter(|r| r.sys == i)
                    .all(|r| r.ordered_ok && !r.closing)
            {
                self.check_system_order(i, &running);
            }
        }
    }

    fn system_done(&mut self, sys: usize, report: &ShutdownReport) {
        if !report.coordinator_failures.is_empty() {
            self.violate(
                "S4: coordinator failure without an injected fault",
                report.coordinator_failures.join("; "),
            );
        }
        let actors: Vec<(bool, usize)> = self
            .actors
            .iter()
            .filter(|a| a.sys == Some(sys))
            .map(|a| (a.aref.child_handle().is_alive(), a.instance))
            .collect();
        for (alive, instance) in actors {
            let dropped = self.world.lock().insts[instance].dropped.is_some();
            if alive || !dropped {
                self.violate(
                    "S3: a complete system shutdown left a managed actor running",
                    format!("w{instance} alive={alive} dropped={dropped}"),
                );
            }
        }
        let roots: Vec<usize> = (0..self.roots.len())
            .filter(|&r| self.roots[r].sys == sys && !self.roots[r].done)
            .collect();
        for root in roots {
            let children: Vec<_> = self.roots[root]
                .slots
                .iter()
                .map(|s| match s {
                    Slot::Worker(c) => c.snapshot(),
                    Slot::Nested(n) => n.snapshot(),
                })
                .collect();
            self.root_done(root, &children);
        }
    }

    /// Instances currently running (started, not stopping, not dropped).
    fn running(&self) -> BTreeSet<usize> {
        let s = self.world.lock();
        s.insts
            .iter()
            .enumerate()
            .filter(|(_, i)| {
                i.started_end.is_some() && i.stopped_begin.is_none() && i.dropped.is_none()
            })
            .map(|(n, _)| n)
            .collect()
    }

    fn members(&self, running: &BTreeSet<usize>, prefix: &str) -> Vec<usize> {
        let s = self.world.lock();
        let nested = format!("{prefix}/");
        running
            .iter()
            .copied()
            .filter(|&i| {
                s.insts[i]
                    .slot
                    .as_deref()
                    .is_some_and(|slot| slot == prefix || slot.starts_with(&nested))
            })
            .collect()
    }

    /// Units in start order: each later unit must be fully finished (state
    /// dropped) before any member of an earlier unit begins stopping: its
    /// `stopped()`, or, for one that skips it (a non-trapping actor ended
    /// by the coordinator's `Shutdown`, E3), its state's drop, which comes
    /// no earlier than its stop.
    fn check_order(&self, kind: &'static str, units: &[Vec<usize>]) {
        // A linked member can be stopped by a later unit's exit, out of the
        // coordinator's order (and before the units in between): skip it.
        let linked: std::collections::HashSet<ActorId> = {
            let s = self.world.lock();
            self.links
                .iter()
                .flat_map(|l| [l.a.id(), l.b.id()])
                .chain(s.uncertain.iter().copied())
                .collect()
        };
        // A member stops early on its own when a panic was injected on one
        // of its turns (a `Down` handler, a handler, or a job's `done`
        // callback still running while the coordinator waits for a later
        // unit), and so does a sibling a restart round of its supervisor,
        // begun at another slot, was recorded stopping (`CStop` for its
        // generation's slot, [`crate::evidence::collateral`]). Only those
        // members are excused from stopping in order; they still witness
        // when their unit finished, and every other member of the unit is
        // checked.
        crate::evidence::drain();
        let early: std::collections::HashSet<usize> = {
            let s = self.world.lock();
            let round_stopped = |i: usize| {
                s.insts[i].call.is_some_and(|c| {
                    let c = &s.calls[c];
                    crate::evidence::collateral(s.sups[c.inst].trace, c.decl, c.mark)
                })
            };
            units
                .iter()
                .flatten()
                .copied()
                .filter(|&i| s.insts[i].turn_panicked || round_stopped(i))
                .collect()
        };
        let units: Vec<Vec<usize>> = {
            let s = self.world.lock();
            units
                .iter()
                .map(|u| {
                    let linked = u
                        .iter()
                        .any(|&i| s.insts[i].id.is_some_and(|id| linked.contains(&id)));
                    if linked {
                        Vec::new()
                    } else {
                        u.clone()
                    }
                })
                .collect()
        };
        let found = {
            let s = self.world.lock();
            let first_stop = |u: &Vec<usize>| {
                u.iter()
                    .filter(|i| !early.contains(i))
                    .filter_map(|&i| s.insts[i].stopped_begin.or(s.insts[i].dropped))
                    .min()
            };
            // None while any member's state is still alive (S3 reports that).
            let last_drop = |u: &Vec<usize>| -> Option<u64> {
                u.iter()
                    .map(|&i| s.insts[i].dropped)
                    .collect::<Option<Vec<u64>>>()
                    .and_then(|d| d.into_iter().max())
            };
            let mut found = None;
            'outer: for i in 0..units.len() {
                for j in i + 1..units.len() {
                    if let (Some(stop), Some(drop)) = (first_stop(&units[i]), last_drop(&units[j]))
                    {
                        if stop < drop {
                            let describe = |u: &Vec<usize>| -> String {
                                u.iter()
                                    .map(|&m| {
                                        let x = &s.insts[m];
                                        format!(
                                            "w{m}({}: stop {:?} drop {:?} reason {:?} returned {:?})",
                                            x.slot.as_deref().unwrap_or("-"),
                                            x.stopped_begin,
                                            x.dropped,
                                            x.handle.as_ref().and_then(|h| h.exit_reason()),
                                            x.returned
                                        )
                                    })
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            };
                            found = Some(format!(
                                "unit {i} [{}] began stopping before unit {j} [{}] finished",
                                describe(&units[i]),
                                describe(&units[j])
                            ));
                            break 'outer;
                        }
                    }
                }
            }
            found
        };
        if let Some(detail) = found {
            self.violate(kind, detail);
        }
    }

    fn check_tree_order(&self, root: usize, running: &BTreeSet<usize>) {
        let units: Vec<Vec<usize>> = self.roots[root]
            .paths
            .iter()
            .map(|(p, _)| self.members(running, p))
            .collect();
        self.check_order(
            "V9: supervisor children did not stop in reverse declaration order",
            &units,
        );
        for (path, count) in &self.roots[root].paths {
            if *count > 0 {
                let units: Vec<Vec<usize>> = (0..*count)
                    .map(|j| self.members(running, &format!("{path}/c{j}")))
                    .collect();
                self.check_order(
                    "V9: supervisor children did not stop in reverse declaration order",
                    &units,
                );
            }
        }
    }

    fn check_system_order(&self, sys: usize, running: &BTreeSet<usize>) {
        let units: Vec<Vec<usize>> = self
            .units
            .iter()
            .filter(|(s, _)| *s == sys)
            .map(|(_, u)| match *u {
                Unit::Actor(a) => {
                    let i = self.actors[a].instance;
                    if running.contains(&i) {
                        vec![i]
                    } else {
                        Vec::new()
                    }
                }
                Unit::Root(r) => self.members(running, &format!("r{r}")),
            })
            .collect();
        self.check_order(
            "S2: system shutdown did not stop targets in reverse admission order",
            &units,
        );
        for root in 0..self.roots.len() {
            if self.roots[root].sys == sys {
                self.check_tree_order(root, running);
            }
        }
    }

    /// Fence one actor: true if it is alive and answered (so it handled
    /// everything queued before).
    async fn fence(&mut self, aref: &ActorRef<Worker>) -> bool {
        if !aref.child_handle().is_alive() {
            return false;
        }
        let nonce = self.next_nonce();
        let msg = Do {
            nonce,
            lane: 0,
            timer: None,
            act: Act::Noop,
        };
        match aref
            .request_with_timeout(msg, LONG + self.queued_sleep)
            .await
        {
            Ok(n) => {
                if n != nonce {
                    self.violate(
                        "R2: a reply reached the wrong request",
                        format!("{n} for {nonce}"),
                    );
                }
                true
            }
            Err(ActorError::ActorStopped(_) | ActorError::NoProc) => {
                if rt::timeout(LONG, aref.wait_exit()).await.is_err() {
                    self.violate(
                        "L7: a stopping actor never published its exit",
                        String::new(),
                    );
                }
                false
            }
            Err(_) => {
                self.violate(
                    "liveness: an actor did not answer a fence behind all queued work",
                    String::new(),
                );
                false
            }
        }
    }

    /// Supervisors not mid-transition (no child starting, backing off or
    /// stopping) within 15 s of virtual time.
    async fn settle_supervisors(&mut self) -> bool {
        // A slot still `Running` an instance whose exit began is not settled
        // either: a restart is pending (its supervisor has not handled the
        // exit yet; it may wait for the instance's owned members, S8, then
        // back off). If at the bound nothing is busy and every pending
        // restart is of an instance that already published its exit, the
        // tree counts as settled, so V5 still reports a supervisor that
        // never handles it. Each attempt decides on one observation, taken
        // with no yield in between.
        for attempt in 1..=300 {
            let (busy, dying, unpublished) = self.slot_states();
            if !busy && (!dying || (attempt == 300 && !unpublished)) {
                self.settled_at = Some(self.world.lock().tick());
                return true;
            }
            if attempt < 300 {
                rt::sleep(Duration::from_millis(50)).await;
            }
        }
        false
    }

    /// One observation of every supervised slot: one is starting, backing
    /// off or stopping (`busy`); one still `Running` an instance whose exit
    /// began (`dying`); and one of those has not published its exit
    /// (`unpublished`).
    fn slot_states(&self) -> (bool, bool, bool) {
        let mut snapshots: Vec<ChildSnapshot> = Vec::new();
        for root in &self.roots {
            for slot in &root.slots {
                snapshots.push(match slot {
                    Slot::Worker(c) => c.snapshot(),
                    Slot::Nested(n) => n.snapshot(),
                });
            }
        }
        let nested: Vec<SupervisedChild<Worker>> =
            self.world.lock().nested.values().cloned().collect();
        snapshots.extend(nested.iter().map(|c| c.snapshot()));
        let busy = snapshots.iter().any(|c| {
            !matches!(
                c.state,
                ChildState::Running
                    | ChildState::Stopped
                    | ChildState::Failed
                    | ChildState::Ignored
            )
        });
        let s = self.world.lock();
        let published = |i: usize| {
            s.insts[i]
                .handle
                .as_ref()
                .is_some_and(|h| h.exit_reason().is_some())
        };
        let began = |i: usize| {
            let x = &s.insts[i];
            published(i)
                || x.stopped_begin.is_some()
                || x.dropped.is_some()
                || s.refs
                    .iter()
                    .any(|(j, a)| *j == i && a.context().exit_pending())
        };
        let (mut dying, mut unpublished) = (false, false);
        for c in snapshots.iter().filter(|c| c.state == ChildState::Running) {
            if let Some(i) = c.actor_id.and_then(|id| s.instance_of(id)) {
                if began(i) {
                    dying = true;
                    unpublished |= !published(i);
                }
            }
        }
        (busy, dying, unpublished)
    }

    /// Cancel timers, collect detached requests, and fence every actor
    /// until nothing is in flight. False if supervisors did not settle.
    async fn quiesce(&mut self) -> bool {
        trace(|| "quiesce".into());
        while !self.timers.is_empty() {
            self.cancel_timer(0);
        }
        // Like `self.timers`: cancelled here; their tasks must end before
        // the leak check passes (`leaks` waits for the task count to return
        // to the baseline), so `payload_checks` sees their payloads dropped.
        for t in std::mem::take(&mut self.fx_timers) {
            t.cancellation_token.cancel();
        }
        self.collect_pending().await;
        self.collect_starts().await;
        for _ in 0..2 {
            for aref in self.targets() {
                self.fence(&aref).await;
            }
            // Sleep rather than yield: under the canonical schedule (and
            // PCT) a yielding driver can be picked again at once and starve
            // everyone else, while a timer fires only once nothing is ready.
            rt::sleep(Duration::from_millis(1)).await;
            if !self.settle_supervisors().await {
                return false;
            }
        }
        for aref in self.targets() {
            self.fence(&aref).await;
        }
        // The settled stamp V5 judges by comes after every fence: a child
        // that died during them is restarted (or its tree failed) first.
        self.settle_supervisors().await
    }

    fn find(&mut self, id: ActorId) -> Option<ActorRef<Worker>> {
        self.targets().into_iter().find(|a| a.id() == id)
    }

    /// Properties that hold once everything settled: Down and Exit delivery
    /// (X1, X3, X5), link propagation, exit reasons (L4) and no actor
    /// stopping without a cause.
    async fn eventual(&mut self) {
        let monitors = self.world.lock().monitors.clone();
        for m in monitors {
            let Some(published) = m.target.exit_reason() else {
                continue;
            };
            let Some(watcher) = self.world.lock().instance_of(m.watcher) else {
                continue;
            };
            let received = |d: &Self| -> Vec<ExitReason> {
                d.world.lock().insts[watcher]
                    .downs
                    .iter()
                    .filter(|(r, _)| *r == m.mref)
                    .map(|(_, reason)| reason.clone())
                    .collect()
            };
            for r in received(self) {
                // 0.8 (X1): a monitor installed after the target's death
                // point gets `NoProc`; one installed before, its reason.
                if r != published && r != ExitReason::NoProc {
                    self.violate(
                        "X1: Down carried a different reason than the target published",
                        format!("{r:?} vs {published:?}"),
                    );
                }
            }
            if m.demonitored || !received(self).is_empty() {
                continue;
            }
            let Some(waref) = self.find(m.watcher) else {
                continue;
            };
            let mut alive = false;
            for _ in 0..5 {
                alive = self.fence(&waref).await;
                if !alive || !received(self).is_empty() {
                    break;
                }
                rt::sleep(Duration::from_millis(10)).await;
            }
            if alive && received(self).is_empty() {
                self.violate(
                    "X1: no Down for an exited target",
                    format!("watcher w{watcher}, outside={}", m.outside),
                );
            }
        }

        // The parent's side of a `start_link` whose waiter consumed a
        // failure is the start's notice disposition (X8, `start_checks`),
        // not an ordinary link notice.
        let consumed = |d: &Self, l: &LinkRec| {
            l.start.is_some_and(|i| {
                let s = d.world.lock();
                let r = &s.starts[i];
                r.waited && r.answer.as_ref().is_some_and(StartAns::not_ready)
            })
        };
        // A wait abandoned after the launch let the parent's trap flag at
        // the child's publication decide (5.2: a `Normal` notice to a
        // non-trapping waiting parent is dropped): unknown while the
        // parent's own `started()`, which may set it, had not returned.
        let undecided = |d: &Self, l: &LinkRec| {
            l.start.is_some_and(|i| {
                let s = d.world.lock();
                let r = &s.starts[i];
                r.answer.is_none() && r.answer_op.is_some() && !r.parent_settled
            })
        };
        let links: Vec<(ActorRef<Worker>, ActorRef<Worker>, bool, u64)> = self
            .links
            .iter()
            .filter(|l| !l.unlinked)
            .flat_map(|l| {
                let parent_side = (!consumed(self, l) && !undecided(self, l))
                    .then(|| (l.a.clone(), l.b.clone(), l.trap_a, l.at));
                parent_side
                    .into_iter()
                    .chain([(l.b.clone(), l.a.clone(), l.trap_b, l.at)])
            })
            .collect();
        for (w, p, trap, at) in links {
            let (wid, pid) = (w.id(), p.id());
            if wid == pid {
                continue;
            }
            let pair_unlinked = self.links.iter().any(|l| {
                l.unlinked
                    && ((l.a.id(), l.b.id()) == (wid, pid) || (l.a.id(), l.b.id()) == (pid, wid))
            });
            let calls = self
                .links
                .iter()
                .filter(|l| {
                    (l.a.id(), l.b.id()) == (wid, pid) || (l.a.id(), l.b.id()) == (pid, wid)
                })
                .count();
            let uncertain = {
                let s = self.world.lock();
                s.uncertain.contains(&wid) || s.uncertain.contains(&pid)
            };
            let toggled = self
                .traps
                .get(&wid)
                .is_some_and(|(_, changed)| *changed > at);
            // A link is one edge however often it was made: a failure the
            // parent's `start_link` waiter consumed suppressed its notice
            // (design 5.2), whatever other `link` call made it too; an
            // undecided disposition is undecided for every call.
            let suppressed = self.links.iter().any(|l| {
                (l.a.id(), l.b.id()) == (wid, pid) && (consumed(self, l) || undecided(self, l))
            });
            if pair_unlinked || uncertain || toggled || suppressed {
                continue;
            }
            let Some(published) = p.child_handle().exit_reason() else {
                continue;
            };
            let exits = |d: &Self| -> Vec<ExitReason> {
                let s = d.world.lock();
                s.instance_of(wid)
                    .map(|i| {
                        s.insts[i]
                            .exits
                            .iter()
                            .filter(|(from, _)| *from == pid)
                            .map(|(_, r)| r.clone())
                            .collect()
                    })
                    .unwrap_or_default()
            };
            for r in exits(self) {
                // 0.8 (X3): a link made after the peer's death point is a
                // late link, whose notice is `NoProc`.
                if r != published && r != ExitReason::NoProc {
                    self.violate(
                        "X3: Exit carried a different reason than the peer published",
                        format!("{r:?} vs {published:?}"),
                    );
                }
            }
            let mut alive = false;
            for _ in 0..5 {
                alive = self.fence(&w).await;
                if !alive || !trap || !exits(self).is_empty() {
                    break;
                }
                rt::sleep(Duration::from_millis(10)).await;
            }
            let owned = self.owners.get(&wid) == Some(&pid);
            if !alive {
                if !trap {
                    self.linked_reason(wid, &published, owned);
                }
                continue;
            }
            if trap {
                let n = exits(self).len();
                if n == 0 {
                    self.violate(
                        "X3: a trapping linked actor never received Exit",
                        String::new(),
                    );
                } else if n > calls {
                    self.violate(
                        "X5: Exit delivered more often than links were made",
                        format!("{n} > {calls}"),
                    );
                }
            } else if published != ExitReason::Normal {
                self.violate(
                    "X3: a non-trapping linked actor survived its peer's abnormal exit",
                    format!("peer {published:?}"),
                );
            } else if owned {
                self.violate(
                    "S8: an owned child survived its parent's Normal exit",
                    String::new(),
                );
            }
        }

        self.unlink_checks();
        self.settle_start_downs().await;
        self.start_checks();

        let standalone: Vec<(ActorId, usize, Option<ExitReason>)> = self
            .actors
            .iter()
            .map(|a| (a.aref.id(), a.instance, a.aref.child_handle().exit_reason()))
            .collect();
        for (id, instance, exit) in standalone {
            let (may_stop, panicked, started_panicked, trap_flag, signalled) = {
                let s = self.world.lock();
                (
                    s.may_stop.contains(&id),
                    s.insts[instance].panicked,
                    s.insts[instance].started_panicked,
                    s.trap_flag.get(&id).map(|f| f.0),
                    s.signalled.contains(&id),
                )
            };
            let Some(exit) = exit else { continue };
            if !may_stop {
                self.violate(
                    "M: an actor stopped without any cause",
                    format!("w{instance} {exit:?}"),
                );
            }
            // A panic sets the reason, but until the death point an
            // untrapped exit signal or link notice still replaces it
            // (semantics.md L3, `Lifecycle!LateSignalWins`; OTP: a signal
            // during `terminate` kills with its own reason). The only
            // non-abnormal reason a signal can carry is `Shutdown`.
            // The flag that counts is the last one known before the exit:
            // `started()`'s, a handler's (`Cmd::Trap`) or a driver
            // `trap_exit` on the live actor, whichever came last. A driver
            // call that raced the exit leaves it unknown until a later known
            // value replaces it; unknown counts as not trapping: it only
            // excuses a `Shutdown`, the one reason either flag allows. The
            // flag only says how a signal would be handled: the excuse also
            // needs a cause that could have sent one (`State::signalled`).
            let trapping = trap_flag == Some(Some(true));
            let late_shutdown = exit == ExitReason::Shutdown(None) && !trapping && signalled;
            // L5: a handler panic (not one in `started()`) whose only cause
            // was the panic itself (no kill, signal or link could skip the
            // hook) still runs `stopped()`.
            {
                let s = self.world.lock();
                let x = &s.insts[instance];
                if panicked
                    && !x.started_panicked
                    && x.started_end.is_some()
                    && x.stopped_begin.is_none()
                    && s.causes.get(&id) == Some(&1)
                {
                    let detail = format!("w{instance} {exit:?}");
                    drop(s);
                    self.violate("L5: stopped() did not run after a handler panic", detail);
                }
            }
            // 0.9 (design 2.3): an untrapped exit signal held while started()
            // ran outranks its panic (row 3 over row 4: in OTP the signal
            // kills the initialising process first). The trap flag that
            // counts is the one read when started() returned, which a later
            // TrapExit op may have changed, so any shutdown is accepted here,
            // if something could have sent the signal.
            let held_signal_wins = started_panicked && exit.is_shutdown() && signalled;
            if panicked && !exit.is_abnormal() && !late_shutdown && !held_signal_wins {
                self.violate(
                    "L4: an actor that panicked exited with a non-abnormal reason",
                    format!("w{instance} {exit:?}"),
                );
            }
            // X8: with one possible cause, a driver stop, shutdown or
            // stop_with_reason on a live actor is the reason it publishes.
            // A destructor panic after the death point (the state, a queued
            // message, a job's discarded result or callback) never changes
            // the reason (L6), so it does not excuse a mismatch.
            let (only_cause, cleanup, relaxed) = {
                let s = self.world.lock();
                let x = &s.insts[instance];
                (s.causes.get(&id) == Some(&1), x.drop_panicked, x.relaxed)
            };
            if let Some(requested) = self.requested.get(&id) {
                if only_cause && !panicked && !relaxed && *requested != exit {
                    // A heuristic label for triage: with a recorded destructor
                    // panic the likeliest cause is L6, but the mismatch is a
                    // violation either way.
                    let kind = if cleanup {
                        "L6: a destructor panic after the death point changed the exit reason"
                    } else {
                        "X8: an actor published a different reason than its only stop request"
                    };
                    self.violate(
                        kind,
                        format!("w{instance} requested {requested:?}, published {exit:?}"),
                    );
                }
            }
            match self.first_exit.get(&id) {
                Some(first) if *first != exit => self.violate(
                    "L4: a published exit reason changed",
                    format!("w{instance} {first:?} then {exit:?}"),
                ),
                Some(_) => {}
                None => {
                    self.first_exit.insert(id, exit);
                }
            }
        }
    }

    /// A standalone, non-trapping actor whose only possible stop cause was
    /// its link to a peer: a `Normal` peer exit must not have stopped it, and
    /// any other publishes the peer's reason (X3: "exits with the same reason
    /// ... propagates further"). An actor `owned` by that peer (S8: the
    /// peer is its managed `start_link` parent) is stopped by a `Normal`
    /// exit too, as `Shutdown`.
    fn linked_reason(&self, id: ActorId, peer: &ExitReason, owned: bool) {
        let Some(a) = self.actors.iter().find(|a| a.aref.id() == id) else {
            return;
        };
        let Some(exit) = a.aref.child_handle().exit_reason() else {
            return;
        };
        let s = self.world.lock();
        let x = &s.insts[a.instance];
        if s.causes.get(&id) != Some(&1) || x.panicked || x.drop_panicked {
            return;
        }
        let detail = format!("w{} published {exit:?}, peer {peer:?}", a.instance);
        drop(s);
        // 0.8 (E4): a link made after the peer's death point is a late
        // link; a non-trapping caller gets the `NoProc` exit signal and ends
        // `NoProc`, whatever the peer's reason was.
        if exit == ExitReason::NoProc {
            return;
        }
        if *peer == ExitReason::Normal && owned {
            // The polite `Shutdown` at the parent's publication, or a kill
            // at its scope deadline when the parent publishes later than
            // that (unified start 4.1: a slow `started()` or `stopped()`).
            if !matches!(exit, ExitReason::Shutdown(None) | ExitReason::Killed) {
                self.violate(
                    "S8: an owned child ended a Normal parent exit with another reason than Shutdown",
                    detail,
                );
            }
        } else if *peer == ExitReason::Normal {
            self.violate(
                "X3: a non-trapping actor was stopped by a linked peer's Normal exit",
                detail,
            );
        } else if owned
            && matches!(
                exit,
                ExitReason::Shutdown(None) | ExitReason::Kill | ExitReason::Killed
            )
        {
            // S8 (unified start 4.1): the owner's scope sends its polite
            // `Shutdown` ahead of the link notice, and kills a member still
            // alive at its scope deadline (one stuck in `started()`, say).
        } else if exit != *peer {
            self.violate(
                "X3: an actor stopped through a link published another reason than its peer",
                detail,
            );
        }
    }

    /// Collect the waiting starts' answers (each waiter records its own).
    async fn collect_starts(&mut self) {
        for task in std::mem::take(&mut self.waiters) {
            match rt::timeout(LONG * 2, task).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => self.violate("L8: a start's waiter task failed", format!("{e}")),
                Err(_) => self.violate("L8: a start's wait never resolved", String::new()),
            }
        }
    }

    /// Fence the parents whose start notices are owed, once each child
    /// published (the answer comes after publication, so the notice was
    /// disposed of before the fence was queued):
    ///
    /// - an unwaited (abandoned) `start_monitor`'s parent, until its `Down`
    ///   is handled or the parent exits; the `Down` is owed once the parent
    ///   answered fences after the publication for a while (its delivery
    ///   follows the publication, 5.2 step 6). The obligation stays open from the start to the
    ///   publication, however many fences pass while the child lives.
    /// - the parent of an applied non-`Normal` `InitExited`, once: the
    ///   first fence after the answer is conclusive (an answered fence means
    ///   the signal spared it; otherwise it exited, and its reason is
    ///   judged).
    async fn settle_start_downs(&mut self) {
        let owed: Vec<(usize, ActorId)> = {
            let s = self.world.lock();
            s.starts
                .iter()
                .enumerate()
                .filter(|(i, r)| {
                    r.verb == Verb::Monitor
                        && !r.waited
                        && r.downs.is_empty()
                        && !self.down_fenced.contains(i)
                })
                .filter(|(_, r)| r.handle.as_ref().is_some_and(|h| h.exit_reason().is_some()))
                .filter_map(|(i, r)| Some((i, r.parent.as_ref()?.id())))
                .collect()
        };
        // The `Down` is built by the parent's monitor waiter after the
        // publication and delivered after the cell lock is released (5.2
        // step 6), so a fence queued right after the publication can be
        // answered first: retry, as X1 does for an ordinary monitor.
        for (index, parent) in owed {
            let Some(paref) = self.find(parent) else {
                continue;
            };
            let mut alive = false;
            for _ in 0..5 {
                alive = self.fence(&paref).await;
                if !alive || !self.world.lock().starts[index].downs.is_empty() {
                    break;
                }
                rt::sleep(Duration::from_millis(10)).await;
            }
            if alive {
                self.down_fenced.insert(index);
            }
        }
        // An applied `InitExited` ends the parent after its current handler
        // (a long sleep, say): the fence waits that handler out.
        let applied: Vec<(usize, ActorId)> = {
            let s = self.world.lock();
            s.starts
                .iter()
                .enumerate()
                .filter(|(i, _)| !self.applied_fence.contains_key(i))
                .filter(|(_, r)| r.verb == Verb::Link && r.waited)
                .filter(|(_, r)| {
                    matches!(&r.answer, Some(StartAns::Exited { reason, pending: false })
                        if *reason != ExitReason::Normal)
                })
                .filter_map(|(i, r)| Some((i, r.parent.as_ref()?.id())))
                .collect()
        };
        for (index, parent) in applied {
            let alive = match self.find(parent) {
                Some(paref) => self.fence(&paref).await,
                None => false,
            };
            self.applied_fence.insert(index, (alive, self.op));
        }
    }

    /// Unified start (design 16.4): each start's answer against its plan,
    /// once; its notice disposition at every fence until teardown, so a
    /// late forbidden notice is caught and an owed one stays owed.
    fn start_checks(&mut self) {
        let starts = self.world.lock().starts.clone();
        for (index, r) in starts.iter().enumerate() {
            if r.answer.is_some() && self.answer_checked.insert(index) {
                self.answer_check(r);
            }
            if !self.x8_reported.contains(&index) {
                self.notice_check(index, r);
            }
        }
    }

    fn answer_check(&mut self, r: &StartRec) {
        let (Some(id), Some(answer)) = (r.id, r.answer.as_ref()) else {
            return;
        };
        let w = r.instance;
        // Answer only stage 2 gives (a waiter's `ParentExited` aside).
        if let StartAns::Other(e) = answer {
            self.violate(
                "L8: a committed start answered a stage-1 error",
                format!("w{w} {e}"),
            );
        }
        // A waiter's `ParentExited`: the waiting parent's exit began while
        // the child started (5.3), which no plan predicts.
        if *answer == StartAns::ParentExited {
            // The parent's own ref, not `find`: a supervised generation
            // whose supervisor or system is shutting down is no longer a
            // target, yet the kill of that shutdown begins its exit.
            // Read when the answer arrived: a later exit does not count.
            if !r.parent_began {
                self.violate(
                    "L8: a waiter answered ParentExited while its parent's exit had not begun",
                    format!("w{w} {:?}", r.verb),
                );
            }
            return;
        }
        // Row 9: once the admitting gate's close was recorded before the
        // decision, no row gives `Started`, whatever else could intervene.
        if r.gate_closed && *answer == StartAns::Started {
            self.violate(
                "L8: a start answered Started after its admitting gate closed (row 9)",
                format!("w{w} {:?}", r.verb),
            );
        }
        // The answer the plan gives, when nothing else could stop the child
        // or (for a link) its parent while it started.
        if self.undisturbed(r, id) {
            if let Some(expected) = planned(r) {
                if !plan_holds(r, answer, &expected) {
                    self.violate(
                        "L8: a start's answer differs from its plan's (design 2.3)",
                        format!(
                            "w{w} {:?}: {answer:?}, plan {expected:?} (quiet {:?}, parent {:?})",
                            r.verb,
                            r.quiet,
                            r.parent
                                .as_ref()
                                .map(|p| (self.world.lock().name(p.id()), p.exit_reason()))
                        ),
                    );
                }
            }
        }
    }

    /// Nothing but its plan decided a start's result: no stop cause beyond
    /// the commit's reached the child or its parent before `started()`
    /// returned (or, if it never returned, so far), and no trap flag the
    /// driver cannot predict is involved.
    fn undisturbed(&self, r: &StartRec, id: ActorId) -> bool {
        let s = self.world.lock();
        let uncertain = s.uncertain.contains(&id)
            || r.parent
                .as_ref()
                .is_some_and(|p| s.uncertain.contains(&p.id()));
        if uncertain {
            return false;
        }
        if let Some(quiet) = r.quiet {
            return quiet;
        }
        let causes = s.causes.get(&id).copied().unwrap_or(0);
        let parent_causes = r
            .parent
            .as_ref()
            .and_then(|p| s.causes.get(&p.id()).copied())
            .unwrap_or(0);
        let parent_alive = r.parent.as_ref().is_none_or(|p| p.exit_reason().is_none());
        causes == r.causes && parent_causes == r.parent_causes && parent_alive
    }

    fn x8(&mut self, index: usize, kind: &'static str, detail: String) {
        self.x8_reported.insert(index);
        self.violate(kind, detail);
    }

    /// Notice disposition (design 5.2, `NoticeDisposition`; 5.4).
    fn notice_check(&mut self, index: usize, r: &StartRec) {
        let (Some(id), Some(handle), Some(parent)) = (r.id, r.handle.as_ref(), r.parent.as_ref())
        else {
            return;
        };
        let w = r.instance;
        let pname = self.world.lock().name(parent.id());
        let consumed_failure = r.waited && r.answer.as_ref().is_some_and(StartAns::not_ready);
        let downs = self.world.lock().starts[index].downs.clone();
        match r.verb {
            Verb::Monitor if consumed_failure && !downs.is_empty() => self.x8(
                index,
                "X8: a Down for a start_monitor whose waiter consumed the failure",
                format!("w{w} {:?}: {downs:?}", r.answer),
            ),
            // An abandoned (or never-waited) monitor gets its `Down`, with
            // the child's published reason (a waiter that got `Started`
            // made it an ordinary monitor: X1). A received `Down` is judged
            // whatever the parent did later; a missing one only once the
            // parent answered a fence after the publication.
            Verb::Monitor if !r.waited => {
                let Some(published) = handle.exit_reason() else {
                    return;
                };
                if let Some((_, reason)) = downs.first() {
                    if *reason != published {
                        self.x8(
                            index,
                            "X8: an abandoned start_monitor's Down has another reason than the child's",
                            format!("w{w} published {published:?}: {downs:?} (parent {pname})"),
                        );
                    }
                } else if self.down_fenced.contains(&index) {
                    self.x8(
                        index,
                        "X8: an abandoned start_monitor's parent got no Down with the child's reason",
                        format!("w{w} {published:?}: no Down (parent {pname} answered a fence after the publication)"),
                    );
                }
            }
            Verb::Link if consumed_failure => self.link_notice_check(index, r, id, parent),
            _ => {}
        }
    }

    /// A consumed `start_link` failure (design 5.2): its notice is diverted
    /// and consumed, dropped, or (a non-`Normal` `InitExited` to a
    /// non-trapping parent) applied.
    fn link_notice_check(&mut self, index: usize, r: &StartRec, id: ActorId, parent: &ChildHandle) {
        let w = r.instance;
        let pname = self.world.lock().name(parent.id());
        if self
            .links
            .iter()
            .any(|l| l.start == Some(index) && l.unlinked)
        {
            return;
        }
        let (exits, parent_uncertain, parent_causes) = {
            let s = self.world.lock();
            let exits: Vec<ExitReason> = s.instance_of(parent.id()).map_or(Vec::new(), |p| {
                s.insts[p]
                    .exits
                    .iter()
                    .filter(|(from, _)| *from == id)
                    .map(|(_, reason)| reason.clone())
                    // A link made after the child's death point is a late
                    // link: its `NoProc` is not the start's notice (E4).
                    .filter(|reason| *reason != ExitReason::NoProc)
                    .collect()
            });
            let parent_causes = s.causes.get(&parent.id()).copied().unwrap_or(0);
            (exits, s.uncertain.contains(&parent.id()), parent_causes)
        };
        // The parent's trap flag at the publication: its flag at the start
        // (known once its own `started()`, which may set it, returned),
        // unless a `trap_exit` ran between the start and the answer (which
        // follows the publication; an answer with `pending` precedes it, so
        // then any later `trap_exit` may too).
        let toggles: Vec<(bool, u64)> = self
            .trap_log
            .iter()
            .filter(|(who, _, op)| *who == parent.id() && *op > r.op)
            .map(|(_, on, op)| (*on, *op))
            .collect();
        let pending = r.answer.as_ref().is_some_and(StartAns::pending);
        let horizon = match r.answer_op {
            Some(op) if !pending => op,
            _ => u64::MAX,
        };
        let trap_at_publication =
            (r.parent_settled && !parent_uncertain && toggles.iter().all(|(_, op)| *op > horizon))
                .then(|| {
                    self.links
                        .iter()
                        .any(|l| l.start == Some(index) && l.trap_a)
                });
        // A non-`Normal` `InitExited` to a non-trapping parent is applied
        // (5.2), the rest diverted and consumed, or dropped.
        let may_apply = matches!(
            &r.answer,
            Some(StartAns::Exited { reason, .. }) if *reason != ExitReason::Normal
        );
        let applied_reason = match &r.answer {
            Some(StartAns::Exited {
                reason,
                pending: false,
            }) if *reason != ExitReason::Normal => Some(reason.clone()),
            _ => None,
        };
        // A handled `Exit` from the child: never for a diverted (trapping,
        // or timed out) or dropped (`Normal`) notice, consumed by the
        // answer; an applied one is an `Exit` only if the parent began
        // trapping after the publication, before it took the signal.
        let exit_forbidden = match trap_at_publication {
            Some(true) => true,
            Some(false) => !may_apply || toggles.is_empty(),
            None => false,
        };
        if exit_forbidden && !exits.is_empty() {
            self.x8(
                index,
                "X8: an Exit for a start_link whose waiter consumed the failure",
                format!("w{w} {:?}: parent {pname} got {exits:?}", r.answer),
            );
            return;
        }
        // The link is the parent's only stop cause, ever (a supervised
        // parent's supervisor stops it uncounted).
        let only_cause = r.parent_causes == 1
            && parent_causes == 1
            && self.actors.iter().any(|a| a.aref.id() == parent.id());
        // Containment (design 5.2): a timed-out or `Normal` failure never
        // stops its waiting parent, trapping or not (diverted and consumed,
        // or dropped).
        let contained = matches!(
            r.answer,
            Some(StartAns::TimedOut { .. })
                | Some(StartAns::Ignored { .. })
                | Some(StartAns::Failed { .. })
                | Some(StartAns::Exited {
                    reason: ExitReason::Normal,
                    ..
                })
        );
        if only_cause && contained {
            if let Some(reason) = parent.exit_reason() {
                self.x8(
                    index,
                    "X8: a contained start failure stopped its waiting parent",
                    format!("w{w} {:?}: parent {pname} {reason:?}", r.answer),
                );
                return;
            }
        }
        // A non-`Normal` `InitExited` is applied to a waiting non-trapping
        // parent (`FailureEndsNonTrappingParent`), judged by the first
        // fence after the answer, provided no `trap_exit` ran before it.
        let (Some(reason), Some((alive, fenced_at))) =
            (applied_reason, self.applied_fence.get(&index).copied())
        else {
            return;
        };
        let steady =
            trap_at_publication == Some(false) && toggles.iter().all(|(_, op)| *op > fenced_at);
        if !steady {
            return;
        }
        if alive {
            self.x8(
                index,
                "X8: a non-Normal InitExited spared its waiting non-trapping parent",
                format!(
                    "w{w} {:?} (parent {pname}, parent causes {} -> {parent_causes})",
                    r.answer, r.parent_causes
                ),
            );
        } else {
            // Ended by the applied signal alone: with the child's reason.
            self.linked_reason(parent.id(), &reason, false);
        }
    }

    /// After `a.unlink(b)` between two running actors (and no later link of
    /// the pair), neither may hear of the other's exit (X5: unlink removes
    /// the link on both sides).
    fn unlink_checks(&self) {
        for u in &self.unlinks {
            let (aid, bid) = (u.a.id(), u.b.id());
            let pair = |l: &LinkRec| {
                (l.a.id(), l.b.id()) == (aid, bid) || (l.a.id(), l.b.id()) == (bid, aid)
            };
            if self.links.iter().any(|l| pair(l) && l.at > u.at) {
                continue;
            }
            {
                let s = self.world.lock();
                if s.uncertain.contains(&aid) || s.uncertain.contains(&bid) {
                    continue;
                }
            }
            for (me, other) in [(&u.a, &u.b), (&u.b, &u.a)] {
                let (mid, oid) = (me.id(), other.id());
                if other.child_handle().exit_reason().is_none() {
                    continue;
                }
                let s = self.world.lock();
                let Some(i) = s.instance_of(mid) else {
                    continue;
                };
                if s.insts[i].exits.iter().any(|(from, _)| *from == oid) {
                    let detail = format!("w{i} from {}", s.name(oid));
                    drop(s);
                    self.violate("X5: an Exit arrived from a peer after unlink", detail);
                    continue;
                }
                // A standalone actor whose only stop causes were its links to
                // this peer must outlive the peer.
                let links = self
                    .links
                    .iter()
                    .filter(|l| l.a.id() == mid || l.b.id() == mid)
                    .collect::<Vec<_>>();
                let only_peer = links.iter().all(|l| pair(l));
                let standalone = self.actors.iter().any(|a| a.aref.id() == mid);
                let x = &s.insts[i];
                // S8 (unified start 4.1): ownership outlives an unlink. A
                // member owned by this peer gets the scope's polite
                // `Shutdown` at the peer's publication, or its deadline kill.
                let owned_stop = self.owners.get(&mid) == Some(&oid)
                    && matches!(
                        me.child_handle().exit_reason(),
                        Some(ExitReason::Shutdown(None) | ExitReason::Killed)
                    );
                if standalone
                    && only_peer
                    && !owned_stop
                    && s.causes.get(&mid).copied().unwrap_or(0) as usize == links.len()
                    && !x.panicked
                    && !x.drop_panicked
                    && me.child_handle().exit_reason().is_some()
                {
                    let detail = format!(
                        "w{i} {:?} after {} {:?}",
                        me.child_handle().exit_reason(),
                        s.name(oid),
                        other.child_handle().exit_reason()
                    );
                    drop(s);
                    self.violate("X5: an actor died through a link it had removed", detail);
                }
            }
        }
    }

    async fn teardown(&mut self) {
        if self.quiesce().await {
            // Every tree the driver never closed is settled: a restart the
            // contract requires has happened by now (V1, V2, V5 oracles).
            // The tick of quiesce's last settled observation, taken after
            // its final fences: a child that died during them (a job
            // callback's panic, say) has been restarted by then, or its
            // tree has failed.
            let tick = self.settled_at.expect("quiesce settled the supervisors");
            for root in &self.roots {
                let failure = root.sup.as_ref().and_then(|s| s.failure());
                let mut s = self.world.lock();
                let sup = &mut s.sups[root.inst];
                if sup.closed_at.is_none() {
                    sup.settled = Some(tick);
                    sup.failure = failure;
                }
            }
            self.eventual().await;
        }
        for root in 0..self.roots.len() {
            if self.roots[root].done {
                continue;
            }
            let Some(sup) = self.roots[root].sup.clone() else {
                continue;
            };
            trace(|| format!("teardown: shutdown r{root}"));
            let report = sup.shutdown(LONG).await;
            if report.complete {
                self.root_done(root, &report.children);
            } else {
                self.violate(
                    "V9: supervisor shutdown did not complete",
                    format!("r{root}"),
                );
            }
        }
        for i in 0..self.systems.len() {
            let Some(system) = self.systems[i].system.take() else {
                continue;
            };
            self.system_stopping(i);
            trace(|| format!("teardown: shutdown system {i}"));
            let report = system.shutdown(LONG).await;
            self.systems[i].shut = true;
            if report.complete {
                self.system_done(i, &report);
            } else {
                self.violate(
                    "S2: system shutdown did not complete",
                    format!("system {i}"),
                );
            }
        }
        for a in &self.actors {
            if a.sys.is_none() {
                a.aref.child_handle().stop();
            }
        }
        let actors: Vec<(ActorRef<Worker>, usize)> = self
            .actors
            .iter()
            .map(|a| (a.aref.clone(), a.instance))
            .collect();
        for (aref, instance) in actors {
            if rt::timeout(LONG, aref.wait_exit()).await.is_err() {
                self.violate(
                    "L3: an actor did not exit after stop",
                    format!("w{instance}"),
                );
            }
        }
        self.collect_pending().await;
        // Answers only: the disposition checks ran in `eventual`, before
        // teardown stopped the parents.
        self.collect_starts().await;
        // Design 3 (`AbortInvisible`): a refused start never ran a hook.
        for &i in &self.refused {
            if self.world.lock().insts[i].started_begin.is_some() {
                self.violate("L8: a refused start ran started()", format!("w{i}"));
            }
        }
        self.collect_fx(true).await;
        self.world.lock().nested.clear();
    }
}

/// The child of a waiting verb, and its wait unless it is abandoned now (a
/// dropped `Starting` abandons the wait, design 5.4). A later abandonment
/// drops it after its first pending poll, or (never polled, so nothing is
/// consumed) once a non-waiting observer (`ready()`) has its result: after
/// the publication of a failed start, whose notice was then diverted.
fn waiting<T: Send + 'static>(
    starting: Starting<Worker, T>,
    abandon: Abandon,
    monitor: fn(&T) -> Option<MonitorRef>,
) -> Result<Launched, StartError> {
    use std::future::IntoFuture;
    use std::task::Poll;
    let aref = starting.actor_ref().map_err(Clone::clone)?;
    let answer = move |result: Result<T, StartError>| {
        let mref = result.as_ref().ok().and_then(monitor);
        (Some(StartAns::of(&result)), mref)
    };
    let wait: Launched = match abandon {
        Abandon::Launch => {
            drop(starting);
            return Ok((aref, None));
        }
        Abandon::No => (aref, Some(Box::pin(async move { answer(starting.await) }))),
        Abandon::AfterPoll => (
            aref,
            Some(Box::pin(async move {
                let mut wait = starting.into_future();
                match std::future::poll_fn(|cx| Poll::Ready(wait.as_mut().poll(cx))).await {
                    Poll::Ready(result) => answer(result),
                    Poll::Pending => (None, None),
                }
            })),
        ),
        Abandon::AfterDivert => {
            let child = aref.clone();
            (
                aref,
                Some(Box::pin(async move {
                    let _ = rt::timeout(LONG, child.ready()).await;
                    drop(starting);
                    (None, None)
                })),
            )
        }
    };
    Ok(wait)
}

/// The system index of a placement in one of the driver's groups
/// (`fz-s{i}-g{j}`).
fn system_of(placed: &Placed) -> Option<usize> {
    match placed {
        Placed::Group { name } => name.strip_prefix("fz-s")?.split('-').next()?.parse().ok(),
        _ => None,
    }
}

/// A waiter's answer, recorded in the waiter's task as soon as it arrives.
///
/// L8 (design 5.2, 7: `FailureAfterPublication`,
/// `NameFreeBeforeObservation`): a failure answered without `pending` comes
/// after the child's publication, so its state is dropped, its exit is
/// published and its name no longer names it.
fn answered(
    world: &World,
    index: usize,
    child: &ActorRef<Worker>,
    answer: Option<StartAns>,
    mref: Option<MonitorRef>,
) {
    let (instance, name, parent) = {
        let mut s = world.lock();
        s.starts[index].answer_op = Some(s.op);
        let r = &s.starts[index];
        (r.instance, r.name.clone(), r.parent.clone())
    };
    // Abandoned after launch: its notice is an ordinary one (5.4).
    let Some(answer) = answer else {
        world.lock().starts[index].waited = false;
        return;
    };
    // Readiness final (design 2.4, `ReadinessFinal`), at the answer: a
    // `Started` comes only after `started()` returned ready.
    if answer == StartAns::Started {
        let returned = world.lock().insts[instance].returned;
        if !returned.is_some_and(|o| o.ready()) {
            world.violate(
                "L8: a start answered Started without started() returning ready",
                format!("w{instance} returned {returned:?}"),
            );
        }
    }
    if answer.not_ready() && !answer.pending() {
        let dropped = world.lock().insts[instance].dropped.is_some();
        let published = child.child_handle().exit_reason().is_some();
        let named = name.as_deref().and_then(holder) == Some(child.id());
        if !dropped || !published || named {
            world.violate(
                "L8: a failed start was answered before its publication",
                format!("w{instance} {answer:?}: dropped {dropped}, published {published}, named {named}"),
            );
        }
    }
    let mut s = world.lock();
    // A started start_monitor's monitor is an ordinary one from here (X1).
    if let (Some(mref), Some(parent)) = (mref, parent) {
        s.monitors.push(crate::world::MonRec {
            watcher: parent.id(),
            target: child.child_handle(),
            mref,
            demonitored: false,
            outside: true,
        });
    }
    let parent_began = s.starts[index].parent.as_ref().is_some_and(|p| {
        p.exit_reason().is_some()
            || s.refs
                .iter()
                .any(|(_, a)| a.id() == p.id() && a.context().exit_pending())
    });
    s.starts[index].parent_began = parent_began;
    s.starts[index].answer = Some(answer);
}

/// What a start's plan resolves to when nothing else intervenes (design
/// 2.3): `None` when the init timer and the hook race too closely to say.
fn planned(r: &StartRec) -> Option<StartAns> {
    let hooks = r.hooks;
    if let Some(t) = r.timeout_ms {
        let sleep = hooks.started_sleep_ms();
        if t < sleep {
            return Some(StartAns::TimedOut { pending: false });
        }
        if t <= sleep + TIMER_MARGIN_MS {
            return None;
        }
    }
    if hooks.started_panic() {
        return Some(StartAns::Exited {
            reason: ExitReason::Panic(String::new()),
            pending: false,
        });
    }
    Some(match hooks.init.0.outcome {
        InitOutcome::Ready | InitOutcome::Continue | InitOutcome::Panic => StartAns::Started,
        InitOutcome::Error => StartAns::Failed { pending: false },
        InitOutcome::Ignore => StartAns::Ignored { pending: false },
        InitOutcome::Stop(r) => StartAns::Exited {
            reason: reason(r),
            pending: false,
        },
    })
}

/// An owned start under a supervised generation (`StartRec::closable`) whose
/// answer the supervisor, an ancestor the driver does not count as a stop
/// cause, explains (design 4.1), with the recorded event that implies it:
/// the gate close of the supervisor it is admitted through, recorded before
/// the readiness decision (row 9, `Shutdown`), or its decision recording
/// row 2 after its kill (`Killed`: a scope deadline's, the driver's own
/// kills being stop causes). Anything else, a start with no such event
/// included, is judged against the plan.
fn closed_by_supervisor(r: &StartRec, answer: &StartAns, expected: &StartAns) -> bool {
    if !r.closable {
        return false;
    }
    match answer {
        StartAns::Exited {
            reason: ExitReason::Killed,
            ..
        } => r.id.is_some_and(|id| {
            crate::evidence::drain();
            crate::evidence::killed_before_decision(id)
        }),
        StartAns::Exited {
            reason: ExitReason::Shutdown(None),
            ..
        } => {
            r.gate_closed
                && *expected == StartAns::Started
                && !r.id.is_some_and(|id| {
                    crate::evidence::drain();
                    crate::evidence::killed_first(id)
                })
        }
        _ => false,
    }
}

/// A start's `answer` agrees with its plan's `expected` one. When the
/// admitting supervisor's gate closed before a ready decision, row 9 decides
/// it (`Shutdown`), unless its kill came first (row 2).
fn plan_holds(r: &StartRec, answer: &StartAns, expected: &StartAns) -> bool {
    if r.gate_closed && *expected == StartAns::Started {
        return matches!(
            answer,
            StartAns::Exited {
                reason: ExitReason::Shutdown(None) | ExitReason::Killed,
                ..
            }
        ) && closed_by_supervisor(r, answer, expected);
    }
    resolves_as(answer, expected) || closed_by_supervisor(r, answer, expected)
}

/// `answer` is `expected` (a panic's message aside).
fn resolves_as(answer: &StartAns, expected: &StartAns) -> bool {
    match (answer, expected) {
        (
            StartAns::Exited {
                reason: ExitReason::Panic(_),
                ..
            },
            StartAns::Exited {
                reason: ExitReason::Panic(_),
                ..
            },
        ) => true,
        (a, b) => a.same_kind(b),
    }
}

/// Restart budget (V5) and Temporary children (V1) from the factory log.
fn budget_checks(world: &World) {
    let mut s = world.lock();
    let calls = s.calls.clone();
    let mut found = Vec::new();
    let mut seen: HashMap<(usize, String), usize> = HashMap::new();
    let mut retries: Vec<Vec<(Duration, &str)>> = vec![Vec::new(); s.sups.len()];
    for c in &calls {
        let n = seen.entry((c.inst, c.slot.clone())).or_default();
        *n += 1;
        if *n > 1 {
            if c.mode == RestartMode::Temporary {
                found.push((
                    "V1: a Temporary child was constructed twice",
                    c.slot.clone(),
                ));
            }
            retries[c.inst].push((c.at, &c.slot));
        }
    }
    for (inst, log) in retries.iter().enumerate() {
        let SupInst {
            max_restarts,
            window,
            cohort,
            ..
        } = s.sups[inst].clone();
        if !cohort {
            // A OneForOne retry is one action, stamped at its admission:
            // the factory call's time is the grant's.
            for (i, (t, _)) in log.iter().enumerate() {
                let in_window = log[..=i].iter().filter(|(u, _)| *t - *u < window).count();
                if in_window > max_restarts {
                    found.push((
                        "V5: more restarts than the budget within one window",
                        format!("instance {inst}: {in_window} > {max_restarts} in {window:?}"),
                    ));
                    break;
                }
            }
            continue;
        }
        // A cohort round is one action however many children it rebuilds,
        // charged when it is selected, before the cohort stops and the
        // backoff: its rebuilds come later by an unbounded delay, so their
        // times are not the grants'. What the factory log does fix: a round
        // calls each slot at most once and only while it is current, so the
        // next round's grant follows its calls. Split the log where a slot
        // repeats: each segment's first call starts a distinct round whose
        // grant lies after the previous segment's first call and no later
        // than its own first call (a merged segment only undercounts).
        // `max_restarts + 1` rounds forced into less than one window break
        // V5. (Retries before the tree is ready are per-child grants at
        // their call, inside the same bounds.)
        let mut firsts: Vec<Duration> = Vec::new();
        let mut open: Vec<&str> = Vec::new();
        for (t, slot) in log {
            if firsts.is_empty() || open.contains(slot) {
                firsts.push(*t);
                open.clear();
            }
            open.push(slot);
        }
        for i in 0..firsts.len() {
            let Some(last) = firsts.get(i + max_restarts) else {
                break;
            };
            let earliest = if i == 0 {
                Duration::ZERO
            } else {
                firsts[i - 1]
            };
            if *last - earliest < window {
                found.push((
                    "V5: more restarts than the budget within one window",
                    format!(
                        "instance {inst}: {} rounds within {:?} < {window:?}",
                        max_restarts + 1,
                        *last - earliest
                    ),
                ));
                break;
            }
        }
    }
    for (kind, detail) in found {
        s.violate(kind, detail);
    }
}

/// Builds a nested subtree generation: records the slot's factory call
/// (parent budget, V3 over the old subtree) and declares fresh children
/// under a new supervisor instance.
#[allow(clippy::too_many_arguments)]
fn nested_configure(
    world: Arc<World>,
    root: usize,
    parent_inst: usize,
    path: String,
    mode: RestartMode,
    children: Vec<WorkerDef>,
    groups: Vec<ExecutionGroup>,
    cfg: SupervisorConfig,
) -> impl Fn(&mut SupervisorBuilder) -> Result<(), SupervisorError> + Send + Sync + 'static {
    move |builder: &mut SupervisorBuilder| {
        let call = factory_call(&world, parent_inst, &path, mode);
        if world.armed() & site::CONFIGURE_PANIC != 0 && !world.in_caller() {
            factory_outcome(&world, call, Outcome::Panic);
            world.count(site::CONFIGURE_PANIC);
            crate::fault::inject_panic(&world, 0, "fuzz: injected configure panic");
        }
        let inst = new_sup_inst(&world, root, &cfg);
        {
            let trace = sup_trace(builder);
            let mut s = world.lock();
            s.sups[inst].trace = trace;
            s.sups[inst].call = Some(call);
        }
        for (j, w) in children.iter().enumerate() {
            let p = format!("{path}/c{j}");
            let group = &groups[w.group as usize % groups.len()];
            let child = builder.add(worker_spec(world.clone(), inst, p.clone(), *w, group))?;
            let mut s = world.lock();
            s.decl.insert(p.clone(), j + 1);
            s.nested.insert(p, child);
        }
        Ok(())
    }
}

impl Driver {
    /// One fault-injection step.
    async fn fault(&mut self, fault: FaultOp) {
        match fault {
            FaultOp::Arm { sites, mask } => self.world.arm(sites & mask),
            FaultOp::Send {
                to,
                cmd,
                request,
                timeout,
            } => {
                let Some(aref) = self.pick(to) else { return };
                let owner = self.world.lock().instance_of(aref.id());
                if matches!(cmd, FaultCmd::Panic) {
                    self.may_stop(aref.id());
                }
                let bomb = Bomb::new(&self.world, site::MSG_DROP, owner);
                if !request {
                    let _ = aref.send(Fx {
                        nonce: 0,
                        cmd,
                        bomb,
                    });
                    return;
                }
                if self.fx_pending.len() >= MAX_PENDING {
                    self.collect_fx(false).await;
                    if self.fx_pending.len() >= MAX_PENDING {
                        return;
                    }
                }
                let nonce = self.next_nonce();
                let msg = Fx { nonce, cmd, bomb };
                let world = self.world.clone();
                let ms = timeout.map(|t| t as u64);
                let task = rt::spawn(async move {
                    // The caller's context, from its first poll.
                    world.add_caller(crate::fault::task());
                    let start = now();
                    // Unbounded unless a timeout is given: a deferred reply
                    // must still be answered, at the latest at its owner's
                    // death point (R6).
                    let deadline = match ms {
                        Some(ms) => spawned_concurrency::Deadline::after(Duration::from_millis(ms)),
                        None => spawned_concurrency::Deadline::Never,
                    };
                    let reply = match aref.send_request(msg, deadline) {
                        Ok(rx) => rx.await,
                        Err(e) => Err(e),
                    };
                    let reply = reply.map(|mut a: Answer| {
                        a.bomb.defuse();
                        a.nonce
                    });
                    (nonce, ms, now() - start, reply)
                });
                // Also before its first poll: a task dropped unpolled drops
                // the request here.
                self.world.add_caller(Some(task.id()));
                self.fx_pending.push(task);
            }
            FaultOp::Timer {
                to,
                ms,
                interval,
                cmd,
            } => {
                if self.fx_timers.len() >= MAX_TIMERS {
                    return;
                }
                let Some(aref) = self.pick(to) else { return };
                // A repeating job, deferral or helper would grow without bound.
                let cmd = match cmd {
                    FaultCmd::Pipe { .. } | FaultCmd::Defer | FaultCmd::Helper(_) if interval => {
                        FaultCmd::Reply
                    }
                    cmd => cmd,
                };
                if matches!(cmd, FaultCmd::Panic) {
                    self.may_stop(aref.id());
                }
                let owner = self.world.lock().instance_of(aref.id());
                let msg = Fx {
                    nonce: 0,
                    cmd,
                    bomb: Bomb::new(&self.world, site::MSG_DROP, owner),
                };
                let period = Duration::from_millis(1 + ms as u64 % 5_000);
                let timer = if interval {
                    send_interval(period, aref.context(), msg)
                } else {
                    send_after(period, aref.context(), msg)
                };
                self.fx_timers.push(timer);
            }
        }
    }

    /// Collect the `Fx` requests: at a fence (or when the bound is reached)
    /// only those already resolved, since a deferred one waits for its
    /// token; `all` after teardown, when every owner has exited, so every
    /// deferred token was answered or dropped.
    async fn collect_fx(&mut self, all: bool) {
        let (ready, waiting) = std::mem::take(&mut self.fx_pending)
            .into_iter()
            .partition(|h| all || h.is_finished());
        self.fx_pending = waiting;
        for handle in ready {
            match rt::timeout(LONG * 2, handle).await {
                Ok(Ok((nonce, ms, elapsed, reply))) => {
                    let deferred = self.world.lock().deferred.contains(&nonce);
                    self.check_reply(nonce, ms.unwrap_or(u64::MAX), elapsed, reply, deferred)
                }
                Ok(Err(e)) => self.violate("R1: a request task failed", format!("{e}")),
                Err(_) => self.violate("R1: a request never resolved", String::new()),
            }
        }
    }
}

/// After the leak checks: every injected-fault payload was destroyed exactly
/// once (M6), and one that went off on its owner's own task is that actor's
/// recorded cleanup failure (L6), never a lost one.
fn payload_checks(world: &World) {
    let mut s = world.lock();
    let mut found = Vec::new();
    let mut leaked = 0;
    for (i, b) in s.bombs.iter().enumerate() {
        if b.dropped == 0 {
            leaked += 1;
            if leaked == 1 {
                found.push((
                    "M6: a user payload was never destroyed",
                    format!("payload {i} (site {:#x}, owner {:?})", b.site, b.owner),
                ));
            }
        }
        let Some(Some(task_owner)) = b.fired else {
            continue;
        };
        // A reply that goes off inside the actor's own `reply()` is a panic
        // of its own (`relaxed`); anywhere else on its task it is past D.
        let cleanup = [
            site::MSG_DROP,
            site::REPLY_DROP,
            site::RESULT_DROP,
            site::DONE_DROP,
            site::EMIT_DROP,
        ]
        .contains(&b.site);
        if cleanup && b.owner == Some(task_owner) {
            let x = &s.insts[task_owner];
            if x.reason.is_some() && x.cleanup_failure.is_none() && !b.own_panic {
                found.push((
                    "L6: a destructor panic on the actor's task was not recorded as a cleanup failure",
                    format!("w{task_owner}, payload {i} (site {:#x})", b.site),
                ));
            }
        }
    }
    for (kind, detail) in found {
        s.violate(kind, detail);
    }
}

/// After teardown, every instance's committed startup result (`ready()`):
/// final (design 2.4, `ReadinessFinal`): `Started` only after `started()`
/// returned ready, and the same answer its waiter got.
async fn startup_checks(world: &World) {
    let refs = std::mem::take(&mut world.lock().refs);
    for (instance, aref) in refs {
        let answer = match rt::timeout(LONG, aref.ready()).await {
            Ok(result) => StartAns::of(&result),
            Err(_) => {
                world.violate("L8: ready() never answered", format!("w{instance}"));
                continue;
            }
        };
        let mut s = world.lock();
        let returned = s.insts[instance].returned;
        if answer == StartAns::Started && !returned.is_some_and(|o| o.ready()) {
            s.violate(
                "L8: ready() answered Started without started() returning ready",
                format!("w{instance} returned {returned:?}"),
            );
        }
        if let StartAns::Other(e) = &answer {
            s.violate(
                "L8: ready() answered a stage-1 error",
                format!("w{instance} {e}"),
            );
        }
        // Outcome predictions (design 2.3, 5.5), for every committed ref:
        // a waited, abandoned or never-waited start, or a generation. The
        // kind follows what `started()` returned; an instance that never
        // ran it was stopped first; a reported reason is the published one
        // (`ReportedReasonFinal`).
        let ran = s.insts[instance].started_begin.is_some();
        let kind_ok = match &answer {
            StartAns::Failed { .. } => returned == Some(InitOutcome::Error),
            StartAns::Ignored { .. } => returned == Some(InitOutcome::Ignore),
            StartAns::Started => ran,
            _ => true,
        };
        if !kind_ok {
            s.violate(
                "L8: ready() answered another kind than started() returned",
                format!("w{instance} {answer:?}: returned {returned:?}, ran {ran}"),
            );
        }
        if let StartAns::Exited {
            reason,
            pending: false,
        } = &answer
        {
            let published = aref.child_handle().exit_reason();
            if published.as_ref() != Some(reason) {
                s.violate(
                    "L8: ready() reported another reason than the published one",
                    format!("w{instance} {reason:?}: published {published:?}"),
                );
            }
        }
        let start = s.starts.iter().find(|r| r.instance == instance).cloned();
        if start
            .as_ref()
            .is_some_and(|r| r.gate_closed && answer == StartAns::Started)
        {
            s.violate(
                "L8: ready() answered Started after the admitting gate closed (row 9)",
                format!("w{instance}"),
            );
        }
        if let Some(r) = start {
            let certain = !s.uncertain.contains(&aref.id())
                && r.parent
                    .as_ref()
                    .is_none_or(|p| !s.uncertain.contains(&p.id()));
            if r.quiet == Some(true) && certain {
                if let Some(expected) = planned(&r) {
                    if !plan_holds(&r, &answer, &expected) {
                        s.violate(
                            "L8: ready() differs from the start's plan (design 2.3)",
                            format!("w{instance} {:?}: {answer:?}, plan {expected:?}", r.verb),
                        );
                    }
                }
            }
        }
        let waited = s
            .starts
            .iter()
            .find(|r| r.instance == instance)
            .and_then(|r| r.answer.clone());
        if let Some(waited) = waited {
            if waited != StartAns::ParentExited && !resolves_as(&waited, &answer) {
                s.violate(
                    "L8: ready() and the waiter answered differently",
                    format!("w{instance}: waiter {waited:?}, ready() {answer:?}"),
                );
            }
        }
        s.insts[instance].startup = Some(answer);
    }
}
