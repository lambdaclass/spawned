//! Loom model of the unified start's commits and their lock order
//! (docs/design/unified-start.md sections 3, 5.1 and 6; the "Lock order" row
//! of 16.1). The production protocols are compiled here with Loom's
//! `Mutex`, `RwLock` and atomics:
//!
//! - `src/system/admission.rs`: the owner gate (rank 1), the group's lock
//!   (rank 2) and the scope's state: a start's commit into a group
//!   (`reserve`), a supervised generation's commit (`admit_commit`), the
//!   readiness commit (`ready_commit`) and closure (`close`);
//! - `src/link/table.rs`: the parent's half of the start edge (ranks 3-4);
//! - `src/registry/name_commit.rs`: the name (rank 5, the innermost lock);
//! - `src/start/commitment.rs`: the startup cell's commitment word, the init
//!   timer's commitment and the expiry the instance checks itself (rank 6).
//!
//! `ActorId`, `ExitReason`, `SignalTarget`, the group and scope states, the
//! parent's exit request and the clock are stand-ins. The start's commit and
//! the cell's decision are the production sequences
//! (`tasks/actor/lifecycle.rs` `edge_commit`, `StartupCell::decide`) over
//! the shared cores. `Arc`s are `std` (only the locks and the atomics are
//! explored; reference counts are not part of the protocol).
//!
//! Properties:
//! - two starts of one name: exactly one commits; the loser applies nothing
//!   (no name, no edge, its group slot returned) and reports the winner;
//! - the init timer racing the decision: exactly one commitment wins
//!   `Pending`, the decision sees the timer's (row 1) exactly when it lost,
//!   and a ready child is never `TimedOut`;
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

use admission::{Admission, Admits, Reserve};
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
    exiting: Mutex<bool>,
}
impl Actor {
    fn new(id: u64) -> Arc<Self> {
        Arc::new(Self {
            target: Arc::new(SignalTarget { id: ActorId(id) }),
            links: table::new_link_table(),
            exiting: Mutex::new(false),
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

/// A named `start_link` of `child` by `parent` into `group` (stage 1's
/// commit, `edge_commit` inside `ExecutionGroup::reserve_with`): the owner's
/// gate, the group's slot, the parent's table and exit request, then the
/// name. A refusal applies nothing; the slot choice is undone under the
/// group's lock.
fn start_link(
    gate: Option<&Admission>,
    group: &Mutex<Group>,
    parent: &Actor,
    child: &Actor,
    registry: &Registry,
    name: &str,
) -> Result<(), Refused> {
    admission::reserve(gate, Some(group), |admit| {
        let Reserve::Open(group) = admit else {
            return Err(Refused::Closed);
        };
        if group.free == 0 {
            return Err(Refused::Capacity);
        }
        group.free -= 1;
        let mut named = Ok(Ok(()));
        let installed = table::install_start_edge(
            &parent.target,
            &parent.links,
            &child.target,
            &child.links,
            child.id(),
            || {
                if *parent.exiting.lock().unwrap() {
                    return false;
                }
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
#[derive(Default)]
struct Cell {
    requested: Option<&'static str>,
}

/// The timer's step under the cell lock (`StartupCell::timed_out`).
fn timed_out(cell: &mut Cell, won: bool) {
    if won {
        cell.requested = Some("killed");
    }
}

/// `StartupCell::decide`: the cell lock with the timer's step taken first
/// when the expiry has passed, then the decision (`ready` unless closed or
/// timed out) and its commitment if nothing is committed.
struct Decision {
    /// The instance took the timer's step itself, and it won.
    expired: bool,
    /// The decision saw the timer's commitment (row 1).
    timed: bool,
    /// The decision's own commitment won.
    won: bool,
}
fn decide(cell: &Commitment<Cell>, open: bool) -> Decision {
    let mut expired = false;
    let mut inner = cell.lock_decision(|| {
        expired |= cell.expire_if_due(timed_out);
    });
    let timed = cell.commit() == Commit::TimedOut;
    let row = if open { Commit::Ready } else { Commit::Failed };
    let won = cell.try_commit(&mut inner, row);
    Decision {
        expired,
        timed,
        won,
    }
}

/// The init timer racing the child's decision (`TimeoutNeverKillsReady`,
/// design 6): the timer's task fires at its instant unless cancelled, and
/// the decision takes the timer's step itself once the instant has passed.
/// Exactly one commitment wins `Pending`; the decision sees `TimedOut`
/// exactly when it lost; a ready child is never `TimedOut`.
#[test]
fn ready_commit_races_timer() {
    model("ready_commit_races_timer", || {
        let cell = Arc::new(Commitment::new(Cell::default()));
        let cancel = cell.arm_timer(Expiry).expect("armed while pending");
        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let cancelled = cancelled.clone();
            cancel.on_cancel(Box::new(move || cancelled.store(true, Ordering::Release)));
        }
        let timer = {
            let (cell, cancelled) = (cell.clone(), cancelled.clone());
            spawn(move || {
                // The instant arrives; the task fires unless it was cancelled.
                PASSED.store(true, Ordering::Release);
                !cancelled.load(Ordering::Acquire) && cell.time_out(timed_out)
            })
        };
        let Decision {
            expired,
            timed,
            won: decided,
        } = decide(&cell, true);
        let fired = timer.join().unwrap();
        assert_eq!(
            usize::from(decided) + usize::from(fired) + usize::from(expired),
            1,
            "not exactly one commitment: decided {decided}, timer {fired}, expiry {expired}"
        );
        assert_eq!(
            decided, !timed,
            "the decision's row disagrees with the commitment"
        );
        let requested = cell.lock().requested;
        if decided {
            assert_eq!(cell.commit(), Commit::Ready, "a ready child ended TimedOut");
            assert_eq!(requested, None);
        } else {
            assert_eq!(cell.commit(), Commit::TimedOut);
            assert_eq!(requested, Some("killed"));
        }
    });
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

/// The readiness commit (`Scope::ready_commit` around the cell's decision)
/// racing the closure of the owner's gate, the group or the scope
/// (`ReadyOnlyWhileOpen`, design 5.1): readiness is committed only while
/// admission is open. The closer then looks at the scope (as shutdown's
/// member stop does): if it found it not ready, the child never becomes
/// ready, and a ready child's scope is always marked.
#[test]
fn ready_commit_races_scope_close() {
    for closer in [Closer::Gate, Closer::Group, Closer::Scope] {
        model("ready_commit_races_scope_close", move || {
            let gate = Admission::new();
            let group = group(0);
            let scope = Arc::new(Mutex::new(Scope::default()));
            let cell = Commitment::new(Cell::default());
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
                Some(&group),
                &scope,
                |open| {
                    let decision = decide(&cell, open);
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
/// (`ready_commit`: C's gate, G_p, the scope's state, then the cell). Every
/// path takes gate, then one group, then the inner ranks: no deadlock, and
/// every commit applies.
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
                    Some(&g_c),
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
        let cell = Commitment::new(Cell::default());
        let ready = admission::ready_commit(
            Some(&gate_c),
            Some(&g_p),
            &scope,
            |open| {
                let ready = decide(&cell, open).won && open;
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
