//! Loom model of the unified start's commits and their lock order
//! (docs/design/unified-start.md sections 3, 5.1 and 6; the "Lock order" row
//! of 16.1). The production protocols are compiled here with Loom's
//! `Mutex`, `RwLock` and atomics:
//!
//! - `src/system/admission.rs`: the owner gate (rank 1), the group (looked
//!   up under the gate) and its lock (rank 2), and the scope's state: a
//!   start's commit into a group (`reserve`), a supervised generation's
//!   commit (`admit_commit`), the readiness commit (`ready_commit`) and
//!   closure (`close`);
//! - `src/link/table.rs`: a `start_link`'s commit below the admission locks
//!   (`commit_start_edge`: the parent's table, then its exit request held
//!   through the registration);
//! - `src/registry/name_commit.rs`: the name (rank 5, the innermost lock);
//! - `src/start/commitment.rs`: the child's decision under its exit request,
//!   then the cell lock (`Commitment::decide`, with the expiry recheck), the
//!   commitment word, the init timer's commitment and its cancellation.
//!
//! `ActorId`, `ExitReason`, `SignalTarget`, the group and scope states, the
//! exit requests (`Mutex<bool>`: the exit has begun) and the clock are
//! stand-ins. What remains in the production wrappers is the outermost
//! composition: `ExecutionGroup::reserve_with` running `edge_commit` (here
//! `start_link`), and `ready_commit` running `StartupCell::decide` (here
//! `decide`). `Arc`s are `std` (only the locks and the atomics are
//! explored; reference counts are not part of the protocol).
//!
//! Properties:
//! - two starts of one name: exactly one commits; the loser applies nothing
//!   (no name, no edge, its group slot returned) and reports the winner;
//! - the init timer racing the decision: exactly one commitment wins
//!   `Pending`, the decision sees the timer's (row 1) exactly when it lost,
//!   a ready child is never `TimedOut`, a decision that takes the cell lock
//!   after the expiry passed is `TimedOut`, and the timer is cancelled only
//!   after the commitment's metadata (the cleanup deadline's anchor) is
//!   recorded;
//! - the readiness commit racing the closure of the owner's gate, the group
//!   or the scope: readiness is committed only while admission is open, so
//!   a closer that found the scope not ready never sees it become ready;
//! - cross-group starts (G_p into G_c and G_c into G_p) racing a supervised
//!   commit and a readiness commit that take the same gates and groups:
//!   no deadlock, and every commit applies.
//!
//! Run: `RUSTFLAGS="--cfg spawned_scheduler_loom" cargo test --release
//! -p spawned-concurrency --no-default-features --test start_commit_loom`.
#![cfg(spawned_scheduler_loom)]

mod sync {
    pub(crate) use loom::sync::atomic::{AtomicU8, Ordering};
    pub(crate) use loom::sync::{Mutex, MutexGuard, RwLock};
    pub(crate) use std::sync::{Arc, Weak};
    pub(crate) type LinkRecordAlive = ();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ActorId(u64);
impl ActorId {
    fn raw(self) -> u64 {
        self.0
    }
}

/// A death's reason: the start edge's install never needs one.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExitReason {
    Shutdown,
}

pub(crate) struct SignalTarget {
    id: ActorId,
}

loom::lazy_static! {
    /// The clock: whether the init timer's instant has passed.
    static ref PASSED: loom::sync::atomic::AtomicBool = loom::sync::atomic::AtomicBool::new(false);
}

/// The init timer's expiry instant (production: a runtime or OS instant).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Expiry;
impl Expiry {
    fn passed(self) -> bool {
        PASSED.load(Ordering::Acquire)
    }
}

#[allow(dead_code)]
#[deny(clippy::disallowed_types, clippy::disallowed_methods)] // concurrency/clippy.toml
#[path = "../src/system/admission.rs"]
mod admission;

#[allow(dead_code)]
#[deny(clippy::disallowed_types, clippy::disallowed_methods)] // concurrency/clippy.toml
#[path = "../src/link/table.rs"]
mod table;

#[allow(dead_code)]
#[deny(clippy::disallowed_types, clippy::disallowed_methods)] // concurrency/clippy.toml
#[path = "../src/registry/name_commit.rs"]
mod name_commit;

#[allow(dead_code)]
#[deny(clippy::disallowed_types, clippy::disallowed_methods)] // concurrency/clippy.toml
#[path = "../src/start/commitment.rs"]
mod commitment;

use admission::{Admission, Admits, GroupRef, Reserve};
use commitment::{Commit, Commitment};
use loom::sync::atomic::{AtomicBool, Ordering};
use loom::sync::{Mutex, RwLock};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering as StdOrdering};
use std::sync::Arc;
use table::LinkTable;

fn model(name: &'static str, f: impl Fn() + Sync + Send + 'static) {
    let runs = Arc::new(AtomicUsize::new(0));
    let counted = runs.clone();
    // Unbounded: the protocols are lock-based and small enough to explore
    // every interleaving.
    let builder = loom::model::Builder::new();
    builder.check(move || {
        counted.fetch_add(1, StdOrdering::Relaxed);
        f()
    });
    eprintln!("{name}: {} executions", runs.load(StdOrdering::Relaxed));
}

fn spawn<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> loom::thread::JoinHandle<T> {
    loom::thread::spawn(f)
}

/// A group's admission state: closing, and its free slots.
struct Group {
    closing: bool,
    free: usize,
}
impl Admits for Group {
    fn admits(&self) -> bool {
        !self.closing
    }
    fn close(&mut self) {
        self.closing = true;
    }
}
impl GroupRef for &Mutex<Group> {
    type State = Group;
    fn state(&self) -> &Mutex<Group> {
        self
    }
}
/// The group lookup (production: the group's `Weak` upgraded), which the
/// cores make only once the owner's gate is held, so a start that waits at
/// the gate does not keep the group alive.
fn lookup<'a>(
    gate: Option<&'a Admission>,
    group: &'a Mutex<Group>,
) -> impl FnOnce() -> Option<&'a Mutex<Group>> + 'a {
    move || {
        if let Some(gate) = gate {
            assert!(
                gate.0.try_lock().is_err(),
                "the group was looked up before the owner's gate was held"
            );
        }
        Some(group)
    }
}
fn group(free: usize) -> Arc<Mutex<Group>> {
    Arc::new(Mutex::new(Group {
        closing: false,
        free,
    }))
}

/// A scope's state: admission open, and marked ready.
#[derive(Default)]
struct Scope {
    closed: bool,
    ready: bool,
}
impl Admits for Scope {
    fn admits(&self) -> bool {
        !self.closed
    }
    fn close(&mut self) {
        self.closed = true;
    }
}

type Registry = RwLock<HashMap<String, u64>>;

/// An actor: its link table and its exit request (whether its exit began).
struct Actor {
    target: Arc<SignalTarget>,
    links: LinkTable,
    request: Mutex<bool>,
}
impl Actor {
    fn new(id: u64) -> Arc<Self> {
        Arc::new(Self {
            target: Arc::new(SignalTarget { id: ActorId(id) }),
            links: table::new_link_table(),
            request: Mutex::new(false),
        })
    }
    fn id(&self) -> u64 {
        self.target.id.raw()
    }
    fn records(&self) -> usize {
        table::lock(&self.links).entries.len()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Refused {
    Closed,
    Capacity,
    ParentExited,
    AlreadyStarted(u64),
}

/// A named `start_link` of `child` by `parent` into `group`: stage 1's
/// commit (`ExecutionGroup::reserve_with` running `edge_commit`). The owner's
/// gate, the group's slot, then `commit_start_edge` (the parent's table, its
/// exit request held through the registration) and the name. A refusal
/// applies nothing; the slot choice is undone under the group's lock.
fn start_link(
    gate: Option<&Admission>,
    group: &Mutex<Group>,
    parent: &Actor,
    child: &Actor,
    registry: &Registry,
    name: &str,
) -> Result<(), Refused> {
    admission::reserve(gate, lookup(gate, group), |admit| {
        let Reserve::Open(_, group) = admit else {
            return Err(Refused::Closed);
        };
        if group.free == 0 {
            return Err(Refused::Capacity);
        }
        group.free -= 1;
        let mut named = Ok(Ok(()));
        let installed = table::commit_start_edge(
            &parent.target,
            &parent.links,
            &child.target,
            &child.links,
            child.id(),
            &parent.request,
            |exiting| *exiting,
            || {
                // The registry is the innermost lock.
                named = name_commit::commit_name(
                    registry,
                    name,
                    |holder| *holder,
                    || Ok::<(), ()>(()),
                    || (child.id(), ()),
                );
                matches!(named, Ok(Ok(())))
            },
        );
        let refused = match (installed, named) {
            (true, Ok(Ok(()))) => return Ok(()),
            (_, Ok(Err(holder))) => Refused::AlreadyStarted(holder),
            (false, Ok(Ok(()))) => Refused::ParentExited,
            (_, Err(())) => unreachable!("the admit check never refuses here"),
        };
        group.free += 1;
        Err(refused)
    })
}

/// Two starts of one name, by different parents into different groups (so
/// only the registry orders them): exactly one commits, the loser applies
/// nothing (no name, no edge, its slot returned) and reports the holder
/// (`NameUnique`, `AbortInvisible`).
#[test]
fn two_commits_one_name() {
    model("two_commits_one_name", || {
        let registry = Arc::new(Registry::new(HashMap::new()));
        let (g1, g2) = (group(1), group(1));
        let (p1, p2) = (Actor::new(1), Actor::new(2));
        let (c1, c2) = (Actor::new(3), Actor::new(4));
        let other = {
            let (registry, g2, p2, c2) = (registry.clone(), g2.clone(), p2.clone(), c2.clone());
            spawn(move || start_link(None, &g2, &p2, &c2, &registry, "svc"))
        };
        let mine = start_link(None, &g1, &p1, &c1, &registry, "svc");
        let theirs = other.join().unwrap();
        let ((wg, wp, winner), (lg, lp, loser), refused) = match (&mine, &theirs) {
            (Ok(()), Err(refused)) => ((&g1, &p1, &c1), (&g2, &p2, &c2), refused),
            (Err(refused), Ok(())) => ((&g2, &p2, &c2), (&g1, &p1, &c1), refused),
            _ => panic!("not exactly one winner: {mine:?}, {theirs:?}"),
        };
        assert_eq!(*refused, Refused::AlreadyStarted(winner.id()));
        let names = registry.read().unwrap().clone();
        assert_eq!(names, HashMap::from([("svc".to_string(), winner.id())]));
        assert_eq!((wp.records(), winner.records()), (1, 1));
        assert_eq!(wg.lock().unwrap().free, 0);
        assert_eq!(
            (lp.records(), loser.records()),
            (0, 0),
            "the loser left an edge"
        );
        assert_eq!(lg.lock().unwrap().free, 1, "the loser kept its slot");
    });
}

/// The rest of the cell, under its lock.
struct Cell {
    requested: Option<&'static str>,
    /// The decision's metadata was recorded (read by the timer's cancel
    /// action, which runs under the cell lock).
    recorded: Arc<AtomicBool>,
}
fn cell() -> Arc<Commitment<Cell>> {
    Arc::new(Commitment::new(Cell {
        requested: None,
        recorded: Arc::new(AtomicBool::new(false)),
    }))
}

/// The timer's step under the cell lock (`StartupCell::timed_out`).
fn timed_out(cell: &mut Cell, won: bool) {
    if won {
        cell.requested = Some("killed");
    }
}

/// What a decision found and did.
struct Decision {
    /// The instance took the timer's step itself, and it won.
    expired: bool,
    /// The decision saw the timer's commitment (row 1).
    timed: bool,
    /// The decision's own commitment won.
    won: bool,
}

/// `StartupCell::decide` for a ready return: the child's exit request, then
/// the cell lock with the timer's step taken first when the expiry has
/// passed (`expire_if_due`, then `checked`), then the decision (`ready`
/// unless admission is closed) and its metadata if it won.
fn decide(
    cell: &Commitment<Cell>,
    request: &Mutex<bool>,
    open: bool,
    mut checked: impl FnMut(),
) -> Decision {
    let mut expired = false;
    let (timed, won) = cell.decide(
        request,
        || {
            expired |= cell.expire_if_due(timed_out);
            checked();
        },
        |_, timed| {
            let to = if open { Commit::Ready } else { Commit::Failed };
            (to, (timed, false))
        },
        |cell, (_, won)| {
            cell.requested = Some(if open { "ready" } else { "closed" });
            cell.recorded.store(true, Ordering::Release);
            *won = true;
        },
        |_, _| {},
        || {},
    );
    Decision {
        expired,
        timed,
        won,
    }
}

/// How the clock reaches the timer's instant in `ready_commit_races_timer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Clock {
    /// On its own thread, racing the decision and the timer's task.
    Racing,
    /// Between the decision's expiry check and its cell lock (the
    /// interleaving the recheck under the lock exists for).
    AfterTheCheck,
}

/// The init timer racing the child's decision (`TimeoutNeverKillsReady`,
/// design 6). The clock is driven apart from the timer's delivery: the
/// timer's task fires once the instant has passed unless it was cancelled
/// first, and the decision takes the timer's step itself once the instant
/// has passed. Exactly one commitment wins `Pending`; the decision sees
/// `TimedOut` exactly when it lost; a ready child is never `TimedOut`; a
/// decision whose lock is taken after the instant is `TimedOut`; and a won
/// decision records its metadata before the timer is cancelled.
#[test]
fn ready_commit_races_timer() {
    for clock in [Clock::Racing, Clock::AfterTheCheck] {
        model("ready_commit_races_timer", move || {
            let cell = cell();
            let request = Mutex::new(false);
            let cancel = cell.arm_timer(Expiry).expect("armed while pending");
            let cancelled = Arc::new(AtomicBool::new(false));
            {
                let (cancelled, weak) = (cancelled.clone(), Arc::downgrade(&cell));
                let recorded = cell.lock().recorded.clone();
                cancel.on_cancel(Box::new(move || {
                    // Under the cell lock: a commitment cancelling the timer
                    // has recorded its metadata (the cleanup deadline's
                    // anchor) first.
                    if weak
                        .upgrade()
                        .is_some_and(|c| c.commit() != Commit::Pending)
                    {
                        assert!(
                            recorded.load(Ordering::Acquire),
                            "the timer was cancelled before the commitment was recorded"
                        );
                    }
                    cancelled.store(true, Ordering::Release);
                }));
            }
            drop(cancel);
            let ticking =
                (clock == Clock::Racing).then(|| spawn(|| PASSED.store(true, Ordering::Release)));
            let timer = {
                let (cell, cancelled) = (cell.clone(), cancelled.clone());
                spawn(move || loop {
                    if cancelled.load(Ordering::Acquire) {
                        return false;
                    }
                    if PASSED.load(Ordering::Acquire) {
                        return cell.time_out(timed_out);
                    }
                    loom::thread::yield_now();
                })
            };
            let Decision {
                expired,
                timed,
                won: decided,
            } = decide(&cell, &request, true, || {
                if clock == Clock::AfterTheCheck {
                    PASSED.store(true, Ordering::Release);
                }
            });
            if let Some(ticking) = ticking {
                ticking.join().unwrap();
            }
            let fired = timer.join().unwrap();
            assert_eq!(
                usize::from(decided) + usize::from(fired) + usize::from(expired),
                1,
                "{clock:?}: not exactly one commitment: decided {decided}, timer {fired}, expiry {expired}"
            );
            assert_eq!(
                decided, !timed,
                "the decision's row disagrees with the commitment"
            );
            if clock == Clock::AfterTheCheck {
                assert!(
                    !decided,
                    "a decision that took the cell lock after the expiry committed ready"
                );
            }
            let requested = cell.lock().requested;
            if decided {
                assert_eq!(cell.commit(), Commit::Ready, "a ready child ended TimedOut");
                assert_eq!(requested, Some("ready"));
            } else {
                assert_eq!(cell.commit(), Commit::TimedOut);
                assert_eq!(requested, Some("killed"));
            }
        });
    }
}

/// What closes admission in `ready_commit_races_scope_close`.
#[derive(Clone, Copy, Debug)]
enum Closer {
    /// An ancestor supervisor's or the system's shutdown (`Admission::close`).
    Gate,
    /// The group's shutdown (`GroupInner::close_admission`).
    Group,
    /// The scope's own stop (`Scope::stop`, `Scope::close_admission`).
    Scope,
}

/// The readiness commit (`Scope::ready_commit` around the cell's decision,
/// under the child's exit request) racing the closure of the owner's gate,
/// the group or the scope (`ReadyOnlyWhileOpen`, design 5.1): readiness is
/// committed only while admission is open. The closer then looks at the
/// scope (as shutdown's member stop does): if it found it not ready, the
/// child never becomes ready, and a ready child's scope is always marked.
#[test]
fn ready_commit_races_scope_close() {
    for closer in [Closer::Gate, Closer::Group, Closer::Scope] {
        model("ready_commit_races_scope_close", move || {
            let gate = Admission::new();
            let group = group(0);
            let scope = Arc::new(Mutex::new(Scope::default()));
            let (cell, request) = (cell(), Mutex::new(false));
            let closing = {
                let (gate, group, scope) = (gate.clone(), group.clone(), scope.clone());
                spawn(move || {
                    match closer {
                        Closer::Gate => gate.close(),
                        Closer::Group => admission::close(&group, |_| {}),
                        Closer::Scope => admission::close(&scope, |_| {}),
                    }
                    scope.lock().unwrap().ready
                })
            };
            let (timed, won) = admission::ready_commit(
                Some(&gate),
                lookup(Some(&gate), &group),
                &scope,
                |open| {
                    let decision = decide(&cell, &request, open, || {});
                    let ready = decision.won && open;
                    ((decision.timed, decision.won), ready)
                },
                |scope| scope.ready = true,
            );
            let saw_ready = closing.join().unwrap();
            assert!(!timed && won, "no timer is armed: the decision commits");
            let ready = cell.commit() == Commit::Ready;
            assert_eq!(scope.lock().unwrap().ready, ready, "{closer:?}");
            if !saw_ready {
                assert!(!ready, "{closer:?}: readiness committed after the closure");
            }
        });
    }
}

/// Cross-group starts (design 3, "Cross-group starts"): P in G_p starts a
/// linked child in G_c while C in G_c starts one in G_p, each under its own
/// tree's owner gate. At the same time a supervised generation of P's tree
/// commits into G_c (`admit_commit`: P's gate, G_c, the scope's state, then
/// the registry) and a child of C's tree, placed in G_p, commits readiness
/// (`ready_commit`: C's gate, G_p, the scope's state, the child's exit
/// request, then the cell). Every path takes gate, then one group, then the
/// inner ranks: no deadlock, and every commit applies.
#[test]
fn cross_group_commits() {
    model("cross_group_commits", || {
        let registry = Arc::new(Registry::new(HashMap::new()));
        let (gate_p, gate_c) = (Admission::new(), Admission::new());
        let (g_p, g_c) = (group(2), group(2));
        let (p, c) = (Actor::new(1), Actor::new(2));
        let (p_child, c_child) = (Actor::new(3), Actor::new(4));
        let p_start = {
            let (registry, gate_p, g_c, p, p_child) = (
                registry.clone(),
                gate_p.clone(),
                g_c.clone(),
                p.clone(),
                p_child.clone(),
            );
            spawn(move || start_link(Some(&gate_p), &g_c, &p, &p_child, &registry, "p_child"))
        };
        let c_start = {
            let (registry, gate_c, g_p, c, c_child) = (
                registry.clone(),
                gate_c.clone(),
                g_p.clone(),
                c.clone(),
                c_child.clone(),
            );
            spawn(move || start_link(Some(&gate_c), &g_p, &c, &c_child, &registry, "c_child"))
        };
        let supervised = {
            let (registry, gate_p, g_c) = (registry.clone(), gate_p.clone(), g_c.clone());
            spawn(move || {
                let scope = Mutex::new(Scope::default());
                admission::admit_commit(
                    Some(&gate_p),
                    lookup(Some(&gate_p), &g_c),
                    &scope,
                    || false,
                    || Err(Refused::Closed),
                    || {
                        name_commit::commit_name(
                            &registry,
                            "generation",
                            |holder| *holder,
                            || Ok::<(), ()>(()),
                            || (5, ()),
                        )
                        .unwrap()
                        .map_err(Refused::AlreadyStarted)
                    },
                )
            })
        };
        let scope = Mutex::new(Scope::default());
        let (cell, request) = (cell(), Mutex::new(false));
        let ready = admission::ready_commit(
            Some(&gate_c),
            lookup(Some(&gate_c), &g_p),
            &scope,
            |open| {
                let ready = decide(&cell, &request, open, || {}).won && open;
                (ready, ready)
            },
            |scope| scope.ready = true,
        );
        assert_eq!(p_start.join().unwrap(), Ok(()));
        assert_eq!(c_start.join().unwrap(), Ok(()));
        assert_eq!(supervised.join().unwrap(), Ok(()));
        assert!(ready && scope.lock().unwrap().ready);
        assert_eq!(registry.read().unwrap().len(), 3);
        assert_eq!((p.records(), c.records()), (1, 1));
        assert_eq!((g_p.lock().unwrap().free, g_c.lock().unwrap().free), (1, 1));
    });
}
