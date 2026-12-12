//! Lifecycle trace recording for TLA+ trace validation.
//!
//! With the `lifecycle-trace` feature, `run_supervisor`/`run_child` record one
//! event per action of `verification/tla/Supervision.tla`, tagged with the
//! supervisor's trace id; the reply and job cores record `DeferredReplies.tla`
//! and `DeferredJobs.tla` actions; and the actor runtime records
//! `Lifecycle.tla` actions (`LifeEvent`, see `TraceLifecycle.tla`) for the
//! actors spawned while `record_lifecycle` is on; the `ActorSystem` shutdown
//! coordinator records `Coordinator.tla` actions (`Coordinator`, see
//! `TraceCoordinator.tla`) under the system's trace id.
//! `verification/tla/trace_check.py` then checks that each recorded trace is
//! a behavior of its model.
//!
//! The model's actions are atomic; the code's are not. Every event is
//! recorded inside a process-wide *section*, and code that reads the
//! supervisor's admission gate to decide an action (or closes it) does the
//! read, the decision and the recording in one section. This gives a single
//! linearization of gate flips and gate-dependent actions. Without the
//! feature, sections and recording compile to nothing.
#![doc(hidden)]

/// One recorded model action. `child` is the 1-based declaration index (0
/// for supervisor and environment actions); `arg` is the action's parameter
/// (branch, outcome, exit reason or flag), empty when the action has none;
/// `count` is the retry budget held after `BackoffDone`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub action: &'static str,
    pub child: usize,
    pub arg: &'static str,
    pub count: usize,
    pub round: u64,
}

impl Event {
    pub(crate) fn sup(action: &'static str) -> Self {
        Self::new(action, 0, "")
    }
    /// A `Coordinator.tla` action (see `lifecycle_trace::Coordinator`).
    #[allow(dead_code)] // recording is compiled out without the feature
    pub(crate) fn coordinator(action: &'static str, k: usize, x: &'static str) -> Self {
        Self::new(action, k, x)
    }
    pub(crate) fn new(action: &'static str, child: usize, arg: &'static str) -> Self {
        Self {
            action,
            child,
            arg,
            count: 0,
            round: 0,
        }
    }
    pub(crate) fn count(mut self, count: usize) -> Self {
        self.count = count;
        self
    }
    pub(crate) fn round(mut self, round: u64) -> Self {
        self.round = round;
        self
    }
    /// JSON object understood by `verification/tla/trace_check.py`.
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"a":"{}","c":{},"x":"{}","n":{},"r":{}}}"#,
            self.action, self.child, self.arg, self.count, self.round
        )
    }
}

/// Cross-supervisor ownership event, recorded separately from policy tapes.
#[derive(Debug, Clone)]
pub struct TreeEvent {
    pub action: &'static str,
    pub node: u64,
    pub slot: usize,
    pub generation: u64,
    pub peer: u64,
    pub arity: usize,
    pub cancelled: bool,
}
impl TreeEvent {
    pub(crate) fn new(action: &'static str, node: u64) -> Self {
        Self {
            action,
            node,
            slot: 0,
            generation: 0,
            peer: 0,
            arity: 0,
            cancelled: false,
        }
    }
    pub(crate) fn child(mut self, slot: usize, generation: u64) -> Self {
        self.slot = slot;
        self.generation = generation;
        self
    }
    pub(crate) fn peer(mut self, peer: u64, arity: usize) -> Self {
        self.peer = peer;
        self.arity = arity;
        self
    }
    pub(crate) fn cancelled(mut self, cancelled: bool) -> Self {
        self.cancelled = cancelled;
        self
    }
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"a":"{}","node":{},"slot":{},"gen":{},"peer":{},"arity":{},"cancelled":{}}}"#,
            self.action,
            self.node,
            self.slot,
            self.generation,
            self.peer,
            self.arity,
            self.cancelled
        )
    }
}

/// One pipe-to-self job action of `verification/tla/DeferredJobs.tla`,
/// recorded per owner instance. `job` is a process-wide job number
/// (normalized by the checker); `x` is the action's parameter: the message
/// kind (`emit`, `done`, `deadline`) and fence verdict for `Dispatch`,
/// whether the terminal message was enqueued for `Finish` (`notified`,
/// `quiet`, or `held` when scheduled emits keep the result) and `Release`,
/// and whether a delayed emit was enqueued for `Fire` (`emit`, `dropped`;
/// `release` when it was the last and took a held result).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobEvent {
    pub action: &'static str,
    pub job: u64,
    pub x: &'static str,
    pub keyed: bool,
    pub deadline: bool,
    pub fenced: bool,
    pub release: bool,
}

impl JobEvent {
    pub(crate) fn new(action: &'static str, job: u64) -> Self {
        Self {
            action,
            job,
            x: "",
            keyed: false,
            deadline: false,
            fenced: false,
            release: false,
        }
    }
    /// JSON object understood by `verification/tla/trace_check.py`.
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"a":"{}","j":{},"x":"{}","keyed":{},"dl":{},"fenced":{},"rel":{}}}"#,
            self.action, self.job, self.x, self.keyed, self.deadline, self.fenced, self.release
        )
    }
}

/// One reply-slot action of `verification/tla/DeferredReplies.tla`, recorded
/// per owner instance: `Send`, `Dispatch`, `Discharge` (with the terminal
/// kind in `x`: `ok`, `timeout`, `dropped`, `stopped`, `overloaded`,
/// `abandoned`), `Exit` and `Death`. `req` identifies the slot (normalized by
/// the checker at each `Send`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyEvent {
    pub action: &'static str,
    pub req: u64,
    pub x: &'static str,
}

impl ReplyEvent {
    /// JSON object understood by `verification/tla/trace_check.py`.
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"a":"{}","r":{},"x":"{}"}}"#,
            self.action, self.req, self.x
        )
    }
}

/// One action of `verification/tla/Disposal.tla`: the deadline service's
/// expiry and hand-off, the disposal pool's steps, and the owner's payload
/// hold. On the service thread: `Expire` (a slot's transition; `r` the
/// request, `id` its wake-up item, `x`: `wake` or `none`), `Defer` (an item
/// handed off; `x`: `drop` or `other`) and `Submit` (the visit's items
/// queued; `x`: `spawn` if a worker start was decided). In the pool (`w` the
/// worker): `Begin`, `Take` (`id`, `x` as for `Submit`), `Run` and `Done`
/// (an item starts and returns), `Settle` (a payload's hold check; `x`:
/// `held` or `dropped`), `Wait`, `Woke` and `Retire`. The owner: `Exit`
/// (its hold begins) and `Death` (the hold is released at the death point).
/// Numbers are fresh and normalized by the checker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisposalEvent {
    pub action: &'static str,
    pub w: u64,
    pub id: u64,
    pub r: u64,
    pub x: &'static str,
}

impl DisposalEvent {
    /// JSON object understood by `verification/tla/trace_check.py`.
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"a":"{}","w":{},"id":{},"r":{},"x":"{}"}}"#,
            self.action, self.w, self.id, self.r, self.x
        )
    }
}

/// One base-lifecycle action of `verification/tla/Lifecycle.tla`, recorded
/// for the actors spawned while `record_lifecycle` is on. `t` is the actor
/// the action belongs to (the target of a signal or message, the caller of
/// link/monitor, the receiver of a notice), `s` the other actor or the
/// sender (`ActorId` numbers, normalized by the checker; 0 for outside code),
/// `x` the reason, flag, kind or outcome, `m` the monitor, `o` the notice
/// origin (`death`, `late`) or `sup` for a supervisor's signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifeEvent {
    pub action: &'static str,
    pub t: u64,
    pub s: u64,
    pub x: &'static str,
    pub m: u64,
    pub k: &'static str,
    pub o: &'static str,
}

impl LifeEvent {
    #[allow(dead_code)] // recording is compiled out without the feature
    pub(crate) fn new(action: &'static str, t: u64) -> Self {
        Self {
            action,
            t,
            s: 0,
            x: "",
            m: 0,
            k: "",
            o: "",
        }
    }
    #[allow(dead_code)]
    pub(crate) fn s(mut self, s: u64) -> Self {
        self.s = s;
        self
    }
    #[allow(dead_code)]
    pub(crate) fn x(mut self, x: &'static str) -> Self {
        self.x = x;
        self
    }
    #[allow(dead_code)]
    pub(crate) fn m(mut self, m: u64) -> Self {
        self.m = m;
        self
    }
    #[allow(dead_code)]
    pub(crate) fn k(mut self, k: &'static str) -> Self {
        self.k = k;
        self
    }
    #[allow(dead_code)]
    pub(crate) fn o(mut self, o: &'static str) -> Self {
        self.o = o;
        self
    }
    /// JSON object understood by `verification/tla/trace_check.py`.
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"a":"{}","t":{},"s":{},"x":"{}","m":{},"k":"{}","o":"{}"}}"#,
            self.action, self.t, self.s, self.x, self.m, self.k, self.o
        )
    }
}

/// One action of `verification/tla/Start.tla` (unified start, design
/// 16.2), recorded for the starts made while `record_start` is on. `c` is
/// the child (an `ActorId` number, normalized by the checker; 0 for an
/// action of the parent, a group or a lookup miss); `x`, `y`, `z` and `f`
/// are the action's parameters (see `TraceStart.tla`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartEvent {
    pub action: &'static str,
    pub c: u64,
    pub x: &'static str,
    pub y: &'static str,
    pub z: &'static str,
    pub f: bool,
}

impl StartEvent {
    #[allow(dead_code)] // recording is compiled out without the feature
    pub(crate) fn new(action: &'static str, c: u64) -> Self {
        Self {
            action,
            c,
            x: "",
            y: "",
            z: "",
            f: false,
        }
    }
    #[allow(dead_code)]
    pub(crate) fn x(mut self, x: &'static str) -> Self {
        self.x = x;
        self
    }
    #[allow(dead_code)]
    pub(crate) fn y(mut self, y: &'static str) -> Self {
        self.y = y;
        self
    }
    #[allow(dead_code)]
    pub(crate) fn z(mut self, z: &'static str) -> Self {
        self.z = z;
        self
    }
    #[allow(dead_code)]
    pub(crate) fn f(mut self, f: bool) -> Self {
        self.f = f;
        self
    }
    /// JSON object understood by `verification/tla/trace_check.py`.
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"a":"{}","c":{},"x":"{}","y":"{}","z":"{}","f":{}}}"#,
            self.action, self.c, self.x, self.y, self.z, self.f
        )
    }
}

/// An instance's role in the start trace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum StartRole {
    #[default]
    None,
    Child(u64),
    Parent,
}

/// One action of `verification/tla/Introspection.tla` for one actor
/// recorded while `record_introspection` is on: the activity ends and
/// begins, the status turn's steps (`Status` sent, `Admit`, `Answer`), the
/// exit decision, stops and kills, the drop, D and publication (see
/// `TraceIntrospection.tla` for the list). `x` is the outcome or kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntroEvent {
    pub action: &'static str,
    pub x: &'static str,
}

impl IntroEvent {
    /// JSON object understood by `verification/tla/trace_check.py`.
    pub fn to_json(&self) -> String {
        format!(r#"{{"a":"{}","x":"{}"}}"#, self.action, self.x)
    }
}

/// `Introspection.tla`'s reason class of a final reason: a stop is the
/// model's `Shutdown` (its `stopReq`), whatever reason it carried.
#[allow(dead_code)] // recording is compiled out without the feature
pub(crate) fn intro_reason(reason: &crate::ExitReason) -> &'static str {
    use crate::ExitReason;
    match reason {
        ExitReason::Killed => "Killed",
        ExitReason::Panic(_) => "Panic",
        _ => "Shutdown",
    }
}

/// Model name of an exit reason (`Lifecycle.tla` `Reasons`).
#[allow(dead_code)] // recording is compiled out without the feature
pub(crate) fn life_reason(reason: &crate::ExitReason) -> &'static str {
    use crate::ExitReason;
    match reason {
        ExitReason::Normal => "Normal",
        ExitReason::Shutdown(_) => "Shutdown",
        ExitReason::Panic(_) => "Panic",
        ExitReason::Kill => "Kill",
        ExitReason::Killed => "Killed",
        ExitReason::NoProc => "NoProc",
    }
}

pub(crate) fn flag(value: bool) -> &'static str {
    if value {
        "true"
    } else {
        "false"
    }
}

/// Model name of an exit reason (`Supervision.tla` `Reasons`).
pub(crate) fn reason(reason: Option<&crate::ExitReason>) -> &'static str {
    use crate::ExitReason;
    match reason {
        None => "none",
        Some(ExitReason::Normal) => "Normal",
        Some(ExitReason::Shutdown(_)) => "Shutdown",
        Some(ExitReason::Panic(_)) => "Panic",
        Some(ExitReason::Kill) => "Kill",
        // Supervision.tla has one class per restart behaviour: Killed and
        // NoProc are abnormal, as Kill.
        Some(ExitReason::Killed | ExitReason::NoProc) => "Kill",
    }
}

pub(crate) use imp::*;

#[cfg(feature = "lifecycle-trace")]
mod imp {
    use super::{Event, TreeEvent};
    use crate::system::lock;
    use std::{
        cell::Cell,
        collections::BTreeMap,
        sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            Mutex, MutexGuard,
        },
    };

    /// Identifies one supervisor's trace.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct TraceId(pub(crate) u64);
    impl TraceId {
        pub(crate) fn next() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let id = spawned_rt::ids::next(&NEXT);
            // Under the simulator each world numbers from 1 (D5): a trace an
            // earlier world left untaken must not run into this one.
            #[cfg(spawned_sim)]
            atomic(|| {
                drop(lock(&TRACES).remove(&id));
                drop(lock(&META).remove(&id));
                // Its tree events too, or `take_tree` would return them
                // with this world's and follow their `TAttach` edges.
                lock(&TREES).retain(|event| event.node != id);
            });
            Self(id)
        }
    }

    static TREES: Mutex<Vec<TreeEvent>> = Mutex::new(Vec::new());
    static SECTION: Mutex<()> = Mutex::new(());
    static TRACES: Mutex<BTreeMap<u64, Vec<Event>>> = Mutex::new(BTreeMap::new());
    static JOBS: Mutex<BTreeMap<u64, Vec<super::JobEvent>>> = Mutex::new(BTreeMap::new());
    /// Owner instances whose reply-slot and job events are recorded.
    static WATCHED: Mutex<std::collections::BTreeSet<u64>> =
        Mutex::new(std::collections::BTreeSet::new());

    /// Record the reply-slot and job events of owner instance `owner` (an
    /// `ActorId`'s number) until [`take_replies`] or [`take_jobs`]. Opt-in, so
    /// other tests built with the feature neither accumulate events nor
    /// allocate inside the trace section.
    pub fn watch_deferred(owner: u64) {
        lock(&WATCHED).insert(owner);
    }

    fn watched(owner: u64) -> bool {
        lock(&WATCHED).contains(&owner)
    }

    /// A job number for [`super::JobEvent::job`].
    pub(crate) fn next_job() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        spawned_rt::ids::next(&NEXT)
    }

    /// Record a job action of owner instance `owner` (inside the section).
    pub(crate) fn job(owner: u64, event: impl FnOnce() -> super::JobEvent) {
        atomic(|| {
            if watched(owner) {
                lock(&JOBS).entry(owner).or_default().push(event());
            }
        });
    }

    static REPLIES: Mutex<BTreeMap<u64, Vec<super::ReplyEvent>>> = Mutex::new(BTreeMap::new());
    static DEAD: Mutex<std::collections::BTreeSet<u64>> =
        Mutex::new(std::collections::BTreeSet::new());

    /// Record a reply-slot action of owner instance `owner`.
    pub(crate) fn reply(owner: u64, action: &'static str, req: u64, x: &'static str) {
        atomic(|| {
            if !watched(owner) {
                return;
            }
            // The owner's death closes everything still open in one model
            // step (`Death`); the closes it performs are not separate events.
            if action == "Discharge" && x == "stopped" && lock(&DEAD).contains(&owner) {
                return;
            }
            if action == "Death" && !lock(&DEAD).insert(owner) {
                return;
            }
            // A cleanup deadline after the death point (a slow destructor
            // before publication) is not a step of the reply registry, which
            // is sealed: the model's `CleanupDeadline` precedes death.
            if action == "Stuck" && lock(&DEAD).contains(&owner) {
                return;
            }
            lock(&REPLIES)
                .entry(owner)
                .or_default()
                .push(super::ReplyEvent { action, req, x });
        });
    }

    /// Remove and return the reply events recorded for an owner instance.
    pub fn take_replies(owner: u64) -> Vec<super::ReplyEvent> {
        lock(&WATCHED).remove(&owner);
        lock(&DEAD).remove(&owner);
        lock(&REPLIES).remove(&owner).unwrap_or_default()
    }

    // Linked jobs and their downstream requests (DeferredReplies.tla
    // `JobCallB`, `BDispatch`, `BReply`): while a `pipe_reply*` job's work
    // runs, the thread carries its link (owner instance, request slot); a
    // request it makes to another actor B is recorded on the owner's trace,
    // and B's decisions on that request are recorded there too.
    thread_local! {
        static LINK: Cell<Option<(u64, u64)>> = const { Cell::new(None) };
    }
    /// B's slots requested from a linked job: slot -> (owner, request, deferred).
    static DOWNSTREAM: Mutex<BTreeMap<u64, (u64, u64, bool)>> = Mutex::new(BTreeMap::new());

    /// Run `f` (a linked job's work, or one poll of it) with its link set.
    pub(crate) fn in_link<R>(link: Option<(u64, u64)>, f: impl FnOnce() -> R) -> R {
        struct Restore(Option<(u64, u64)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                LINK.with(|l| l.set(self.0));
            }
        }
        let _restore = Restore(LINK.with(|l| l.replace(link)));
        f()
    }

    /// A request slot `slot` was created at instance `owner`: if the current
    /// thread runs a linked job of a watched instance, it is that request's
    /// downstream call (`CallB`).
    pub(crate) fn downstream_sent(owner: u64, slot: u64) {
        let Some((a, request)) = LINK.with(Cell::get) else {
            return;
        };
        if a == owner {
            return;
        }
        atomic(|| {
            if watched(a) {
                lock(&DOWNSTREAM).insert(slot, (a, request, false));
                crate::lifecycle_trace::reply(a, "CallB", request, "");
            }
        });
    }

    /// B deferred a downstream request (`BDispatch` to `stateB`).
    pub(crate) fn downstream_deferred(slot: u64) {
        atomic(|| {
            let found = lock(&DOWNSTREAM).get_mut(&slot).map(|entry| {
                entry.2 = true;
                (entry.0, entry.1)
            });
            if let Some((a, request)) = found {
                crate::lifecycle_trace::reply(a, "BDispatch", request, "stateB");
            }
        });
    }

    /// A downstream request's slot left OPEN with `kind` (inside the slot's
    /// trace section): B's answer in its turn (`BDispatch` to `done`) or a
    /// later one (`BReply`). The caller's side (abandoned, timeout) is not
    /// B's step: the model folds it into the job's end (`EndDown`).
    pub(crate) fn downstream_closed(slot: u64, kind: &'static str) {
        let Some((a, request, deferred)) = lock(&DOWNSTREAM).remove(&slot) else {
            return;
        };
        if matches!(kind, "abandoned" | "timeout") {
            return;
        }
        if deferred {
            crate::lifecycle_trace::reply(a, "BReply", request, kind);
        } else {
            crate::lifecycle_trace::reply(a, "BDispatch", request, "done");
        }
    }

    /// Remove and return the job events recorded for an owner instance.
    pub fn take_jobs(owner: u64) -> Vec<super::JobEvent> {
        lock(&WATCHED).remove(&owner);
        lock(&JOBS).remove(&owner).unwrap_or_default()
    }

    // Base lifecycle (`Lifecycle.tla`): one process-wide recording at a time.
    static LIFE_ON: AtomicBool = AtomicBool::new(false);
    static MEMBERS: Mutex<std::collections::BTreeSet<u64>> =
        Mutex::new(std::collections::BTreeSet::new());
    static LIFE: Mutex<Vec<super::LifeEvent>> = Mutex::new(Vec::new());

    /// Start recording the base-lifecycle events of every actor spawned from
    /// now on until [`take_lifecycle`]. Tests that record must not run
    /// concurrently with each other.
    pub fn record_lifecycle() {
        atomic(|| {
            lock(&MEMBERS).clear();
            lock(&LIFE).clear();
            LIFE_ON.store(true, Ordering::Release);
        });
    }

    /// Stop recording and return the events in their recorded order (a
    /// linearization: each event is recorded in the critical section of the
    /// state change it describes).
    pub fn take_lifecycle() -> Vec<super::LifeEvent> {
        atomic(|| {
            LIFE_ON.store(false, Ordering::Release);
            lock(&MEMBERS).clear();
            std::mem::take(&mut *lock(&LIFE))
        })
    }

    // Deadline-service disposal (`Disposal.tla`): one process-wide recording
    // at a time.
    static DISPOSAL_ON: AtomicBool = AtomicBool::new(false);
    static DISPOSAL: Mutex<Vec<super::DisposalEvent>> = Mutex::new(Vec::new());

    /// Start recording disposal events until [`take_disposal`]. Tests that
    /// record must not run concurrently with each other or with other
    /// deadline expiries or actor exits in the process.
    ///
    /// The first event, `Pool`, is the pool's state when recording starts
    /// (`w`: idle workers, `r`: workers, `x`: `starting` if a start is in
    /// flight); the checker starts the model from it.
    pub fn record_disposal() {
        crate::reply::disposal::with_pool_state(|idle, workers, starting| {
            atomic(|| {
                let mut events = lock(&DISPOSAL);
                events.clear();
                events.push(super::DisposalEvent {
                    action: "Pool",
                    w: idle as u64,
                    id: 0,
                    r: workers as u64,
                    x: if starting { "starting" } else { "" },
                });
                DISPOSAL_ON.store(true, Ordering::Release);
            });
        });
    }

    /// Stop recording and return the events in their recorded order.
    pub fn take_disposal() -> Vec<super::DisposalEvent> {
        atomic(|| {
            DISPOSAL_ON.store(false, Ordering::Release);
            std::mem::take(&mut *lock(&DISPOSAL))
        })
    }

    fn disposal_on() -> bool {
        DISPOSAL_ON.load(Ordering::Acquire)
    }

    /// Run `f` as one atomic step of the recorded linearization while
    /// disposal events are recorded (and as is otherwise).
    pub(crate) fn disposal_section<R>(f: impl FnOnce() -> R) -> R {
        if disposal_on() {
            atomic(f)
        } else {
            f()
        }
    }

    /// A fresh slot or payload number for a disposal event (0 when off).
    pub(crate) fn disposal_id() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if disposal_on() {
            spawned_rt::ids::next(&NEXT)
        } else {
            0
        }
    }

    /// Record a disposal action (inside the section of the step it names).
    /// An item or request numbered 0 (taken while recording was off), or a
    /// worker step off a worker, is not recorded.
    pub(crate) fn disposal(action: &'static str, w: u64, id: u64, r: u64, x: &'static str) {
        if !disposal_on() {
            return;
        }
        let recorded = match action {
            "Expire" => r != 0,
            "Defer" => id != 0,
            "Take" | "Run" | "Done" | "Settle" => id != 0 && w != 0,
            "Begin" | "Wait" | "Woke" | "Retire" => w != 0,
            _ => true,
        };
        if recorded {
            atomic(|| {
                lock(&DISPOSAL).push(super::DisposalEvent {
                    action,
                    w,
                    id,
                    r,
                    x,
                });
            });
        }
    }

    /// Whether actor `id` is recorded.
    pub(crate) fn life_traced(id: u64) -> bool {
        LIFE_ON.load(Ordering::Acquire) && lock(&MEMBERS).contains(&id)
    }

    /// Run `f` as one atomic step of the recorded linearization if actor
    /// `id` is recorded, for `Lifecycle.tla` or `Introspection.tla` (and as
    /// is otherwise). Every lifecycle section is keyed by the actor whose
    /// locks it takes first, and nested sections use the same key, so the
    /// section is always the outermost lock.
    pub(crate) fn life_section<R>(id: u64, f: impl FnOnce() -> R) -> R {
        // Also for the start trace's actors: a message's admission (`SSend`)
        // and its dispatch (`SHandle`) are then one step each of the same
        // linearization (the item is receivable only after `SSend`).
        if life_traced(id) || start_member(id) || intro_traced(id) {
            atomic(f)
        } else {
            f()
        }
    }

    /// Whether `id` is the start trace's parent or one of its children.
    fn start_member(id: u64) -> bool {
        start_on()
            && (START_PARENT.load(Ordering::Acquire) == id || lock(&START_KIDS).contains(&id))
    }

    // Introspection (`Introspection.tla`): the actors spawned while the
    // recording is on, one log each.
    static INTRO_ON: AtomicBool = AtomicBool::new(false);
    static INTRO: Mutex<BTreeMap<u64, Vec<super::IntroEvent>>> = Mutex::new(BTreeMap::new());
    /// The one watchdog whose events a traced actor's log records (the
    /// model has one watchdog): the first to record one claims the actor.
    static INTRO_WATCHDOG: Mutex<BTreeMap<u64, u64>> = Mutex::new(BTreeMap::new());

    /// Start recording the introspection events of every actor spawned
    /// from now on. Tests that record must not run concurrently.
    pub fn record_introspection() {
        atomic(|| {
            lock(&INTRO).clear();
            lock(&INTRO_WATCHDOG).clear();
            INTRO_ON.store(true, Ordering::Release);
        });
    }

    /// Stop recording; returns actor `id`'s events in their recorded order.
    pub fn take_introspection(id: u64) -> Vec<super::IntroEvent> {
        atomic(|| {
            INTRO_ON.store(false, Ordering::Release);
            lock(&INTRO_WATCHDOG).remove(&id);
            lock(&INTRO).remove(&id).unwrap_or_default()
        })
    }

    pub(crate) fn intro_traced(id: u64) -> bool {
        INTRO_ON.load(Ordering::Acquire) && lock(&INTRO).contains_key(&id)
    }

    /// Run `f` as one atomic step of the recorded linearization if actor
    /// `id` is recorded for `Introspection.tla`.
    pub(crate) fn intro_section<R>(id: u64, f: impl FnOnce() -> R) -> R {
        if intro_traced(id) {
            atomic(f)
        } else {
            f()
        }
    }

    /// Record an introspection action of actor `id` (inside its section).
    pub(crate) fn intro(id: u64, action: &'static str, x: &'static str) {
        if INTRO_ON.load(Ordering::Acquire) {
            if let Some(events) = lock(&INTRO).get_mut(&id) {
                events.push(super::IntroEvent { action, x });
            }
        }
    }

    /// Record a watchdog's action on actor `id` (inside its section).
    /// `Introspection.tla` has one watchdog: the first watchdog to record
    /// one claims the actor's log, and any other watchdog's actions are
    /// recorded with `x = "other"`, which `TraceIntrospection.tla` rejects
    /// (such a trace is outside the model, never silently accepted).
    #[cfg(feature = "introspection")]
    pub(crate) fn intro_watchdog(id: u64, watchdog: u64, action: &'static str, x: &'static str) {
        if !intro_traced(id) {
            return;
        }
        let claimed = *lock(&INTRO_WATCHDOG).entry(id).or_insert(watchdog);
        intro(id, action, if claimed == watchdog { x } else { "other" });
    }

    /// Record an event of actor `t` (inside its section).
    pub(crate) fn life_emit(t: u64, event: impl FnOnce() -> super::LifeEvent) {
        if life_traced(t) {
            lock(&LIFE).push(event());
        }
    }

    /// A new actor instance (after its `start_linked` link, before
    /// `started()`): recorded from now on.
    pub(crate) fn life_spawn(id: u64, parent: u64) {
        if INTRO_ON.load(Ordering::Acquire) {
            atomic(|| {
                lock(&INTRO).insert(id, Vec::new());
            });
        }
        if !LIFE_ON.load(Ordering::Acquire) {
            return;
        }
        atomic(|| {
            lock(&MEMBERS).insert(id);
            lock(&LIFE).push(super::LifeEvent::new("Spawn", id).s(parent));
        });
    }

    // Unified start (`Start.tla`): one process-wide recording at a time, of
    // the starts made while it is on and of their parent P. Events are
    // pushed under the lock of the state they describe (a leaf push);
    // multi-lock steps run in the trace section (`start_section`).
    static START_ON: AtomicBool = AtomicBool::new(false);
    static START_PARENT: AtomicU64 = AtomicU64::new(0);
    static START_KIDS: Mutex<std::collections::BTreeSet<u64>> =
        Mutex::new(std::collections::BTreeSet::new());
    static START: Mutex<Vec<super::StartEvent>> = Mutex::new(Vec::new());
    thread_local! {
        /// A child's notice is being applied to P (the model's Deliver).
        static IN_NOTICE: Cell<bool> = const { Cell::new(false) };
        /// The recorded parent's scope deadline is killing its members (the
        /// model's one `ScopeDeadline` step): their kills are not `SKill`s.
        static IN_SCOPE_KILL: Cell<bool> = const { Cell::new(false) };
    }

    /// Start recording the unified-start events of every start made from
    /// now on, with `parent` (an `ActorId` number, 0 for none) as the
    /// model's P. Tests that record must not run concurrently.
    pub fn record_start(parent: u64) {
        atomic(|| {
            lock(&START_KIDS).clear();
            lock(&START).clear();
            START_PARENT.store(parent, Ordering::Release);
            START_ON.store(true, Ordering::Release);
        });
    }

    /// Stop recording and return the events in their recorded order.
    pub fn take_start() -> Vec<super::StartEvent> {
        atomic(|| {
            START_ON.store(false, Ordering::Release);
            START_PARENT.store(0, Ordering::Release);
            lock(&START_KIDS).clear();
            std::mem::take(&mut *lock(&START))
        })
    }

    /// How many recorded events named `action` (with `x`, if non-empty) the
    /// start trace holds (lets a test wait for an ordering point).
    pub fn start_count(action: &str, x: &str) -> usize {
        lock(&START)
            .iter()
            .filter(|e| e.action == action && (x.is_empty() || e.x == x))
            .count()
    }

    pub(crate) fn start_on() -> bool {
        START_ON.load(Ordering::Acquire)
    }

    /// A start begins: its child `id` is recorded from now on.
    pub(crate) fn start_child(id: u64) -> u64 {
        if !start_on() {
            return 0;
        }
        lock(&START_KIDS).insert(id);
        id
    }

    thread_local! {
        /// The stage-1 commit in progress on this thread: (child, placement,
        /// already recorded).
        static COMMIT: std::cell::Cell<(u64, &'static str, bool)> =
            const { std::cell::Cell::new((0, "", false)) };
    }

    /// A start's stage-1 commit begins on this thread. Its `SCommit` or
    /// `SRefuse` is recorded at the decision point ([`commit_point`]),
    /// under the innermost lock held there (the registry for a named start,
    /// else the parent's exit request or the group), so it is ordered with
    /// `SReleaseName`, `SLookup` and `SReleaseSlot`, recorded under the same
    /// locks.
    pub(crate) fn commit_begin(c: u64, placement: &'static str) {
        COMMIT.set((c, placement, false));
    }

    /// The commit is decided here: `None` committed, `Some(refusal)` refused.
    /// Only the first decision of a commit is recorded.
    pub(crate) fn commit_point(refusal: Option<&'static str>) {
        let (c, placement, done) = COMMIT.get();
        if c == 0 || done {
            return;
        }
        COMMIT.set((c, placement, true));
        start_emit(c, || match refusal {
            None => super::StartEvent::new("SCommit", c).x(placement),
            Some(refusal) => super::StartEvent::new("SRefuse", c).x(refusal),
        });
    }

    /// The commit returned: records its decision if no lock holder did (a
    /// start with no shared lock to order against), and ends it.
    pub(crate) fn commit_end(refusal: Option<&'static str>) {
        commit_point(refusal);
        COMMIT.set((0, "", false));
    }

    /// `id` if it is a recorded child, else 0.
    pub(crate) fn start_child_of(id: u64) -> u64 {
        if start_on() && lock(&START_KIDS).contains(&id) {
            id
        } else {
            0
        }
    }

    /// Start recording the unified-start events with `parent` as the
    /// model's P (its exit begin, death point and publication are recorded
    /// as `PExitBegin`, `PDie` and `PPublish`). Tests that record must not run
    /// concurrently.
    pub fn record_start_parent(parent: &crate::ChildHandle) {
        crate::link::lock_request(&parent.signal_target().request).trace = super::StartRole::Parent;
        record_start(parent.id().raw());
    }

    /// Record an event of recorded child `c` (0: not recorded).
    pub(crate) fn start_emit(c: u64, event: impl FnOnce() -> super::StartEvent) {
        if c != 0 && start_on() {
            lock(&START).push(event());
        }
    }

    /// Record an event of the parent, a group or the environment.
    pub(crate) fn start_emit_env(event: impl FnOnce() -> super::StartEvent) {
        if start_on() {
            lock(&START).push(event());
        }
    }

    /// Run `f` as one step of the start trace's linearization when
    /// recording (it must not await, and no framework lock may be held).
    pub(crate) fn start_section<R>(f: impl FnOnce() -> R) -> R {
        if start_on() {
            atomic(f)
        } else {
            f()
        }
    }

    pub(crate) fn start_admin(role: super::StartRole) {
        if let super::StartRole::Child(c) = role {
            start_emit(c, || super::StartEvent::new("SAdminStop", c));
        }
    }

    pub(crate) fn start_kill(role: super::StartRole, _starting: bool) {
        if let super::StartRole::Child(c) = role {
            if !IN_SCOPE_KILL.with(Cell::get) {
                start_emit(c, || super::StartEvent::new("SKill", c));
            }
        }
    }

    /// S8: the scope deadline of the instance whose exit request is
    /// `owner` kills its members in `f`. For the recorded parent this is one
    /// step, `PScopeDeadline` (`Start.tla` `ScopeDeadline`), and the member
    /// kills inside it are part of it.
    pub(crate) fn start_scope_deadline<R>(
        owner: &crate::link::LinkedExitReason,
        f: impl FnOnce() -> R,
    ) -> R {
        if !start_on() || crate::link::lock_request(owner).trace != super::StartRole::Parent {
            return f();
        }
        atomic(|| {
            start_emit_env(|| super::StartEvent::new("PScopeDeadline", 0));
            let previous = IN_SCOPE_KILL.with(|k| k.replace(true));
            let result = f();
            IN_SCOPE_KILL.with(|k| k.set(previous));
            result
        })
    }

    pub(crate) fn start_exit(role: super::StartRole, reason: &crate::ExitReason) {
        match role {
            super::StartRole::Child(c) => start_emit(c, || {
                super::StartEvent::new("SExit", c).x(super::life_reason(reason))
            }),
            super::StartRole::Parent if !IN_NOTICE.with(Cell::get) => start_emit_env(|| {
                super::StartEvent::new("PExitBegin", 0).x(super::life_reason(reason))
            }),
            _ => {}
        }
    }

    pub(crate) fn start_die(role: super::StartRole, reason: &crate::ExitReason, frozen: bool) {
        match role {
            super::StartRole::Child(c) => start_emit(c, || {
                super::StartEvent::new("SDie", c)
                    .x(super::life_reason(reason))
                    .f(frozen)
            }),
            super::StartRole::Parent => start_emit_env(|| super::StartEvent::new("PDie", 0)),
            super::StartRole::None => {}
        }
    }

    /// A recorded child's run loop took a message of kind `kind` (`Handle`;
    /// exit envelopes are recorded by the exit they begin).
    pub(crate) fn start_dispatch(id: u64, kind: &'static str) {
        if matches!(kind, "req" | "msg") {
            let c = start_child_of(id);
            start_emit(c, || super::StartEvent::new("SHandle", c));
        }
    }

    /// A recorded child unlinked from P (`ChildUnlink`).
    pub(crate) fn start_unlink(own: u64, peer: u64) {
        if start_on() && START_PARENT.load(Ordering::Acquire) == peer {
            let c = start_child_of(own);
            start_emit(c, || super::StartEvent::new("SUnlink", c));
        }
    }

    /// A child's notice to P is applied or enqueued (the model's Deliver):
    /// P's own exit that it begins is part of that step.
    pub(crate) fn start_notice<R>(
        receiver: u64,
        from: u64,
        kind: &'static str,
        reason: &crate::ExitReason,
        f: impl FnOnce() -> R,
    ) -> R {
        if !start_on() || START_PARENT.load(Ordering::Acquire) != receiver {
            return f();
        }
        let c = if lock(&START_KIDS).contains(&from) {
            from
        } else {
            0
        };
        start_emit(c, || {
            super::StartEvent::new("PNotice", c)
                .x(kind)
                .z(super::life_reason(reason))
        });
        let previous = IN_NOTICE.with(|n| n.replace(true));
        let result = f();
        IN_NOTICE.with(|n| n.set(previous));
        result
    }

    /// The model's mailbox item kind of a message of type `M`.
    pub(crate) fn life_kind<M: 'static>() -> &'static str {
        if std::any::TypeId::of::<M>() == std::any::TypeId::of::<crate::monitor::Down>() {
            "down"
        } else {
            "req"
        }
    }

    /// A send or request to `owner` was admitted or refused (`NoProc`). A
    /// `Down` is recorded by its monitor as a notice delivery instead. `from`
    /// is the recorded actor that sent it ([`life_sender`]); an admitted
    /// send of one is the model's actor-to-actor `Send`, anything else a
    /// request from `Ext`.
    pub(crate) fn life_send<M: 'static>(owner: u64, admitted: bool, from: u64) {
        if life_kind::<M>() == "down" {
            return;
        }
        life_emit(owner, || {
            super::LifeEvent::new("Send", owner)
                .s(if admitted { from } else { 0 })
                .x(if admitted { "queued" } else { "noproc" })
        });
        if admitted {
            let c = start_child_of(owner);
            start_emit(c, || super::StartEvent::new("SSend", c));
        }
    }

    /// The recorded actor whose turn (or hook) is sending a plain message
    /// (not a request, not a `Down`) to another actor `owner`; 0 otherwise.
    pub(crate) fn life_sender<M: 'static>(owner: u64, is_send: bool) -> u64 {
        if !is_send || life_kind::<M>() == "down" {
            return 0;
        }
        let current = CURRENT.with(Cell::get);
        if current != 0 && current != owner && life_traced(current) {
            current
        } else {
            0
        }
    }

    /// Run `f` as part of actor `id`'s turn or hook (threads mode).
    pub(crate) fn with_actor<R>(id: u64, f: impl FnOnce() -> R) -> R {
        struct Restore(u64);
        impl Drop for Restore {
            fn drop(&mut self) {
                CURRENT.with(|c| c.set(self.0));
            }
        }
        let _restore = Restore(CURRENT.with(|c| c.replace(id)));
        f()
    }

    type Turn<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

    /// Poll a turn or hook future as part of actor `id` (tasks mode).
    pub(crate) fn in_actor(id: u64, turn: Turn<'_>) -> Turn<'_> {
        Box::pin(InActor { id, turn })
    }
    struct InActor<'a> {
        id: u64,
        turn: Turn<'a>,
    }
    impl std::future::Future for InActor<'_> {
        type Output = ();
        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<()> {
            let id = self.id;
            with_actor(id, || self.turn.as_mut().poll(cx))
        }
    }

    thread_local! {
        /// The recorded actor whose turn this thread is running.
        static CURRENT: Cell<u64> = const { Cell::new(0) };
        static DEPTH: Cell<usize> = const { Cell::new(0) };
        static SUPPRESS_CLOSE: Cell<bool> = const { Cell::new(false) };
    }

    struct Held(#[allow(dead_code)] Option<MutexGuard<'static, ()>>);
    impl Drop for Held {
        fn drop(&mut self) {
            DEPTH.with(|d| d.set(d.get() - 1));
        }
    }

    /// Run `f` as one atomic step of the recorded linearization. Reentrant;
    /// `f` must not await.
    pub(crate) fn atomic<R>(f: impl FnOnce() -> R) -> R {
        let guard = DEPTH.with(|d| {
            let outer = d.get() == 0;
            d.set(d.get() + 1);
            outer.then(|| lock(&SECTION))
        });
        let _held = Held(guard);
        f()
    }

    pub(crate) fn emit(id: TraceId, event: impl FnOnce() -> Event) {
        atomic(|| {
            lock(&TRACES).entry(id.0).or_default().push(event());
        });
    }

    pub(crate) fn emit_some(id: TraceId, event: impl FnOnce() -> Option<Event>) {
        atomic(|| {
            if let Some(event) = event() {
                lock(&TRACES).entry(id.0).or_default().push(event);
            }
        });
    }

    /// Run `f` (a `Core::fail`) so that the gate flip it causes is not
    /// recorded as a separate `Close`: the caller records the model action
    /// whose `Fail` closes the gate.
    pub(crate) fn failing<R>(f: impl FnOnce() -> R) -> R {
        atomic(|| {
            let previous = SUPPRESS_CLOSE.with(|s| s.replace(true));
            let result = f();
            SUPPRESS_CLOSE.with(|s| s.set(previous));
            result
        })
    }

    pub(crate) fn close_suppressed() -> bool {
        SUPPRESS_CLOSE.with(Cell::get)
    }

    pub(crate) fn tree(id: TraceId, make: impl FnOnce(u64) -> TreeEvent) {
        atomic(|| lock(&TREES).push(make(id.0)));
    }
    /// Extract one connected ownership tree in observed order. Other tests'
    /// nodes remain buffered; nested IDs are followed through TAttach events.
    pub fn take_tree(root: u64) -> Vec<TreeEvent> {
        atomic(|| {
            let mut events = lock(&TREES);
            let mut nodes = std::collections::BTreeSet::from([root]);
            loop {
                let before = nodes.len();
                for event in events.iter() {
                    if event.action == "TAttach" && nodes.contains(&event.node) {
                        nodes.insert(event.peer);
                    }
                }
                if nodes.len() == before {
                    break;
                }
            }
            let mut result = Vec::new();
            events.retain(|event| {
                if nodes.contains(&event.node) {
                    result.push(event.clone());
                    false
                } else {
                    true
                }
            });
            result
        })
    }

    /// Remove and return the events recorded for a supervisor.
    pub fn take(id: u64) -> Vec<Event> {
        lock(&TRACES).remove(&id).unwrap_or_default()
    }

    /// Whether a supervisor's trace already holds an event named `action`
    /// (lets a test wait for an ordering point without taking the trace).
    pub fn recorded(id: u64, action: &str) -> bool {
        lock(&TRACES)
            .get(&id)
            .is_some_and(|events| events.iter().any(|e| e.action == action))
    }

    /// Whether a supervisor's trace already holds `action` with parameter
    /// `arg` (e.g. a cohort round's `CEnd` with `complete`).
    pub fn recorded_with(id: u64, action: &str, arg: &str) -> bool {
        lock(&TRACES)
            .get(&id)
            .is_some_and(|events| events.iter().any(|e| e.action == action && e.arg == arg))
    }

    /// The system shutdown coordinator's recorder (`Coordinator.tla`, see
    /// `TraceCoordinator.tla`). One per `begin_shutdown`, keyed by the
    /// system's trace id. Targets are numbered in stop order (1 is the
    /// last-admitted root). Only the coordinator task calls it, one call at a
    /// time, so the recorded order is the coordinator's program order; a
    /// target's `Finish` is recorded when the coordinator observes its join.
    /// What the coordinator does that the model has no step for (the walk of
    /// the remaining targets after the grace expired, which the model folds
    /// into `Emergency`) is not recorded.
    /// Record one `Coordinator.tla` action (`TraceCoordinator.tla` arm):
    /// target `k` in stop order, parameter `x`, target count `n`.
    fn coordinator_step(id: TraceId, action: &'static str, k: usize, x: &'static str, n: usize) {
        emit(id, || Event::coordinator(action, k, x).count(n));
    }
    pub(crate) struct Coordinator {
        id: TraceId,
        state: Mutex<CoordState>,
    }
    struct CoordState {
        /// Admission id -> stop-order index (1-based).
        index: BTreeMap<u64, usize>,
        signalled: Vec<bool>,
        finished: Vec<bool>,
        /// A join in the ordered loop timed out (`GraceExpired`).
        expired: bool,
        /// `Emergency` recorded since the last `Crash` (every target signalled).
        emergency: bool,
    }
    impl Coordinator {
        /// `Begin`: admission closed; `stop_order` are the targets' admission ids.
        pub(crate) fn begin(id: TraceId, stop_order: impl Iterator<Item = u64>) -> Self {
            let index: BTreeMap<u64, usize> =
                stop_order.enumerate().map(|(k, id)| (id, k + 1)).collect();
            let n = index.len();
            coordinator_step(id, "Begin", 0, "", n);
            Self {
                id,
                state: Mutex::new(CoordState {
                    index,
                    signalled: vec![false; n + 1],
                    finished: vec![false; n + 1],
                    expired: false,
                    emergency: false,
                }),
            }
        }
        /// The ordered loop signalled `target` (`StopNext`).
        pub(crate) fn stop_next(&self, target: u64) {
            let mut s = lock(&self.state);
            if s.expired || s.emergency {
                return;
            }
            if let Some(&k) = s.index.get(&target) {
                s.signalled[k] = true;
                coordinator_step(self.id, "StopNext", k, "", 0);
            }
        }
        /// The ordered loop's join of `target` returned (`ok`) or timed out.
        pub(crate) fn joined(&self, target: u64, ok: bool) {
            let mut s = lock(&self.state);
            if s.expired || s.emergency {
                return;
            }
            let Some(&k) = s.index.get(&target) else {
                return;
            };
            if ok {
                s.finished[k] = true;
                coordinator_step(self.id, "Finish", k, "", 0);
                coordinator_step(self.id, "Advance", 0, "", 0);
            } else {
                s.expired = true;
                coordinator_step(self.id, "GraceExpired", 0, "", 0);
            }
        }
        /// The ordered pass ended: `Ordered` if every join returned, else the
        /// grace fallback (`Emergency`) after its kills (`kill`: the code
        /// killed the remaining scopes).
        pub(crate) fn ordered_end(&self, kill: bool) {
            let mut s = lock(&self.state);
            if s.expired {
                s.emergency = true;
                s.signalled.iter_mut().for_each(|x| *x = true);
                coordinator_step(
                    self.id,
                    "Emergency",
                    0,
                    if kill { "kill" } else { "shutdown" },
                    0,
                );
            } else {
                coordinator_step(self.id, "Ordered", 0, "", 0);
            }
        }
        /// The coordinator panicked; `reported`: the failure is visible.
        pub(crate) fn crash(&self, reported: impl FnOnce() -> bool) {
            let mut s = lock(&self.state);
            s.emergency = false;
            coordinator_step(
                self.id,
                "Crash",
                0,
                if reported() { "reported" } else { "lost" },
                0,
            );
        }
        /// The panic fallback finished one pass of stops; `ok`: none panicked,
        /// so every target is signalled (`Emergency`, once per crash).
        pub(crate) fn emergency_signalled(&self, ok: bool) {
            let mut s = lock(&self.state);
            if ok && !s.emergency {
                s.emergency = true;
                s.signalled.iter_mut().for_each(|x| *x = true);
                coordinator_step(self.id, "Emergency", 0, "shutdown", 0);
            }
        }
        /// The coordinator observed `target`'s join (`Finish`, once).
        pub(crate) fn finish(&self, target: u64) {
            let mut s = lock(&self.state);
            let Some(&k) = s.index.get(&target) else {
                return;
            };
            if s.signalled[k] && !s.finished[k] {
                s.finished[k] = true;
                coordinator_step(self.id, "Finish", k, "", 0);
            }
        }
        /// Runtime ownership released (`Join`).
        pub(crate) fn join(&self) {
            coordinator_step(self.id, "Join", 0, "", 0);
        }
    }

    /// What a dumped trace needs besides its events: the constants
    /// `trace_check.py` instantiates the model with.
    struct Meta {
        origin: String,
        strategy: &'static str,
        max_restarts: usize,
        modes: Vec<&'static str>,
    }
    static META: Mutex<BTreeMap<u64, Meta>> = Mutex::new(BTreeMap::new());

    /// Remember a new supervisor's strategy and budget, and the thread
    /// (usually the test) that built it, for [`dump_all`].
    pub(crate) fn describe(id: TraceId, strategy: &'static str, max_restarts: usize) {
        let origin = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        lock(&META).insert(
            id.0,
            Meta {
                origin,
                strategy,
                max_restarts,
                modes: Vec::new(),
            },
        );
    }

    /// Remember the restart mode of the next declared child.
    pub(crate) fn describe_child(id: TraceId, mode: &'static str) {
        if let Some(meta) = lock(&META).get_mut(&id.0) {
            meta.modes.push(mode);
        }
    }

    const COHORT_EVENTS: &[&str] = &[
        "CRequest",
        "CSelect",
        "CAssign",
        "CStop",
        "CKill",
        "CStuck",
        "CClean",
        "CResume",
        "CBegin",
        "CReady",
        "CJoined",
        "Ignore",
        "CRetire",
        "CAck",
        "CEnd",
        "CInitialReady",
        "CClose",
        "CDone",
    ];

    fn sanitize(name: &str) -> String {
        name.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect()
    }

    /// If `LIFECYCLE_TRACE_ALL` names a directory, write a copy of this
    /// finished supervisor's policy tape (and, for a root, its ownership
    /// tree) there, in the formats of the dedicated trace tests. Lets any
    /// test binary built with the feature contribute traces to
    /// `verification/tla/trace_coverage.py` without changing the test; the
    /// events stay buffered, so `take`/`take_tree` still see them.
    pub(crate) fn dump_all(id: TraceId) {
        let meta = lock(&META).remove(&id.0);
        let Some(directory) = std::env::var_os("LIFECYCLE_TRACE_ALL") else {
            return;
        };
        let directory = std::path::PathBuf::from(directory);
        let (events, tree, meta) = atomic(|| {
            let events = lock(&TRACES).get(&id.0).cloned().unwrap_or_default();
            let trees = lock(&TREES);
            let attached = trees
                .iter()
                .any(|e| e.action == "TAttach" && e.peer == id.0);
            let mut tree = Vec::new();
            if !attached {
                let mut nodes = std::collections::BTreeSet::from([id.0]);
                loop {
                    let before = nodes.len();
                    for event in trees.iter() {
                        if event.action == "TAttach" && nodes.contains(&event.node) {
                            nodes.insert(event.peer);
                        }
                    }
                    if nodes.len() == before {
                        break;
                    }
                }
                tree = trees
                    .iter()
                    .filter(|e| nodes.contains(&e.node))
                    .cloned()
                    .collect();
            }
            (events, tree, meta)
        });
        let Some(meta) = meta else { return };
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let name = format!(
            "{}-{}-{}-{}",
            sanitize(&exe),
            sanitize(&meta.origin),
            std::process::id(),
            id.0
        );
        let modes = meta
            .modes
            .iter()
            .map(|m| format!("\"{m}\""))
            .collect::<Vec<_>>()
            .join(",");
        let json =
            |events: &mut dyn Iterator<Item = String>| events.collect::<Vec<_>>().join(",\n");
        let policy = if meta.strategy == "OneForOne" {
            format!(
                "{{\"name\":\"{name}\",\"origin\":\"{}\",\"n\":{},\"modes\":[{modes}],\"max_restarts\":{},\"events\":[\n{}\n]}}\n",
                sanitize(&meta.origin),
                meta.modes.len(),
                meta.max_restarts,
                json(&mut events.iter().map(Event::to_json))
            )
        } else {
            format!(
                "{{\"schema\":\"cohort-v1\",\"name\":\"{name}\",\"origin\":\"{}\",\"strategy\":\"{}\",\"n\":{},\"modes\":[{modes}],\"events\":[\n{}\n]}}\n",
                sanitize(&meta.origin),
                meta.strategy,
                meta.modes.len(),
                json(&mut events
                    .iter()
                    .filter(|e| COHORT_EVENTS.contains(&e.action))
                    .map(Event::to_json))
            )
        };
        let _ = std::fs::create_dir_all(&directory);
        if !meta.modes.is_empty() {
            let _ = std::fs::write(directory.join(format!("policy-{name}.json")), policy);
        }
        if !tree.is_empty() {
            let tree = format!(
                "{{\"schema\":\"tree-v1\",\"name\":\"{name}\",\"origin\":\"{}\",\"root\":{},\"events\":[\n{}\n]}}\n",
                sanitize(&meta.origin),
                id.0,
                json(&mut tree.iter().map(TreeEvent::to_json))
            );
            let _ = std::fs::write(directory.join(format!("tree-{name}.json")), tree);
        }
    }
}

#[cfg(not(feature = "lifecycle-trace"))]
mod imp {
    use super::{Event, TreeEvent};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct TraceId;
    impl TraceId {
        #[inline(always)]
        pub(crate) fn next() -> Self {
            Self
        }
    }

    /// The coordinator recorder compiles to nothing without the feature.
    pub(crate) struct Coordinator;
    impl Coordinator {
        #[inline(always)]
        pub(crate) fn begin(_: TraceId, _: impl Iterator<Item = u64>) -> Self {
            Self
        }
        #[inline(always)]
        pub(crate) fn stop_next(&self, _: u64) {}
        #[inline(always)]
        pub(crate) fn joined(&self, _: u64, _: bool) {}
        #[inline(always)]
        pub(crate) fn ordered_end(&self, _: bool) {}
        #[inline(always)]
        pub(crate) fn crash(&self, _: impl FnOnce() -> bool) {}
        #[inline(always)]
        pub(crate) fn emergency_signalled(&self, _: bool) {}
        #[inline(always)]
        pub(crate) fn finish(&self, _: u64) {}
        #[inline(always)]
        pub(crate) fn join(&self) {}
    }

    #[inline(always)]
    pub(crate) fn tree(_: TraceId, _: impl FnOnce(u64) -> TreeEvent) {}
    #[inline(always)]
    pub(crate) fn atomic<R>(f: impl FnOnce() -> R) -> R {
        f()
    }
    #[inline(always)]
    pub(crate) fn emit(_: TraceId, _: impl FnOnce() -> Event) {}
    #[inline(always)]
    pub(crate) fn emit_some(_: TraceId, _: impl FnOnce() -> Option<Event>) {}
    #[inline(always)]
    pub(crate) fn failing<R>(f: impl FnOnce() -> R) -> R {
        f()
    }
    #[allow(dead_code)] // recording is compiled out without the feature
    #[inline(always)]
    pub(crate) fn reply(_: u64, _: &'static str, _: u64, _: &'static str) {}
    #[allow(dead_code)] // recording is compiled out without the feature
    #[inline(always)]
    pub(crate) fn job(_: u64, _: impl FnOnce() -> super::JobEvent) {}
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn in_link<R>(_: Option<(u64, u64)>, f: impl FnOnce() -> R) -> R {
        f()
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn life_section<R>(_: u64, f: impl FnOnce() -> R) -> R {
        f()
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn life_emit(_: u64, _: impl FnOnce() -> super::LifeEvent) {}
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn intro_section<R>(_: u64, f: impl FnOnce() -> R) -> R {
        f()
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn intro(_: u64, _: &'static str, _: &'static str) {}
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn intro_watchdog(_: u64, _: u64, _: &'static str, _: &'static str) {}
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn life_spawn(_: u64, _: u64) {}
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn life_send<M: 'static>(_: u64, _: bool, _: u64) {}
    #[allow(dead_code, clippy::extra_unused_type_parameters)]
    #[inline(always)]
    pub(crate) fn life_sender<M: 'static>(_: u64, _: bool) -> u64 {
        0
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn with_actor<R>(_: u64, f: impl FnOnce() -> R) -> R {
        f()
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn in_actor<T>(_: u64, turn: T) -> T {
        turn
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn start_on() -> bool {
        false
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn start_child(_: u64) -> u64 {
        0
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn commit_begin(_: u64, _: &'static str) {}
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn commit_point(_: Option<&'static str>) {}
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn commit_end(_: Option<&'static str>) {}
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn start_child_of(_: u64) -> u64 {
        0
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn start_emit(_: u64, _: impl FnOnce() -> super::StartEvent) {}
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn start_emit_env(_: impl FnOnce() -> super::StartEvent) {}
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn start_section<R>(f: impl FnOnce() -> R) -> R {
        f()
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn start_scope_deadline<R>(
        _: &crate::link::LinkedExitReason,
        f: impl FnOnce() -> R,
    ) -> R {
        f()
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn start_notice<R>(
        _: u64,
        _: u64,
        _: &'static str,
        _: &crate::ExitReason,
        f: impl FnOnce() -> R,
    ) -> R {
        f()
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn disposal(_: &'static str, _: u64, _: u64, _: u64, _: &'static str) {}
    #[inline(always)]
    pub(crate) fn disposal_section<R>(f: impl FnOnce() -> R) -> R {
        f()
    }
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn disposal_id() -> u64 {
        0
    }
}

#[cfg(feature = "lifecycle-trace")]
pub use imp::{
    record_disposal, record_introspection, record_lifecycle, record_start, record_start_parent,
    recorded, recorded_with, start_count, take, take_disposal, take_introspection, take_jobs,
    take_lifecycle, take_replies, take_start, take_tree, watch_deferred,
};
