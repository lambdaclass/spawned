//! Read-only introspection: the OTP `process_info` equivalent ([`ActorInfo`]),
//! labels (OTP 27 `proc_lib:set_label`) and crash reports
//! (docs/design/introspection.md, tier 0).
//!
//! Every read here is **out of band** (I1): it loads shared atomics and takes
//! short metadata locks the actor also takes (its exit request, link and
//! monitor tables, label), and never enqueues, wakes, runs user code on the
//! observed actor or waits for a turn. So `info()` answers while a handler is
//! wedged. Nothing here runs on send, dispatch or a turn: the fields are kept
//! by state that already exists (the 0.8 turn phase, the exit request, the
//! final reason) or is written at spawn and by explicit calls (I11).
//!
//! Tasks and threads share these types; both modes expose the same calls
//! (`ActorRef::info`, `Context::info`, `Context::set_label`,
//! `ChildHandle::info`, `ChildHandle::links`, `ChildHandle::monitors`).
//!
//! Tier 1 fields (`activity`, `mailbox`) need the `introspection` feature;
//! without it they read [`Field::Unavailable`] with [`Unavailable::Feature`],
//! so "not compiled" and "could not read" differ.
//!
//! Listings: `ActorSystem::actors`/`snapshot` and
//! `ExecutionGroup::actors`/`snapshot` (tier 0, from the groups' scopes),
//! and, with the `console` feature (in `default`), the process-wide
//! `processes` (OTP `erlang:processes/0`), `info`, `actors_page` and
//! `snapshot`, which also cover bare actors, plus the JSON form of each
//! (`to_json`, schema `SCHEMA`).

use crate::child_handle::ActorId;
use crate::error::ExitReason;
use crate::link::SignalTarget;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

#[cfg(any(feature = "console", feature = "introspection", feature = "async"))]
mod listing;
#[cfg(any(feature = "console", feature = "introspection", feature = "async"))]
pub use listing::*;
/// Tier 1: the activity slot, mailbox counters, clock and interner.
#[cfg(feature = "introspection")]
pub(crate) mod activity;
/// The process-wide actor and system tables.
#[cfg(any(feature = "console", feature = "introspection"))]
pub(crate) mod table;
/// The stall watchdog (tier 1).
#[cfg(feature = "introspection")]
mod watchdog;
/// The JSON wire form.
#[cfg(any(feature = "console", feature = "introspection"))]
mod wire;
#[cfg(feature = "introspection")]
pub use watchdog::*;
/// Every end consumes the fenced kill's bit (CAS only, no record).
#[cfg(all(test, feature = "introspection", not(spawned_sim)))]
mod kill_tests;

/// An instance's tier 1 slot, shared by its mailbox and its metadata; `()`
/// without the `introspection` feature.
#[cfg(feature = "introspection")]
pub(crate) type ActivityHandle = activity::Slot;
/// An instance's tier 1 slot, shared by its mailbox and its metadata; `()`
/// without the `introspection` feature.
#[cfg(not(feature = "introspection"))]
pub(crate) type ActivityHandle = NoActivity;

/// The tier 1 slot of a build without the `introspection` feature.
#[cfg(not(feature = "introspection"))]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct NoActivity;

/// A borrowed tier 1 slot for the run loop's writes (`None` where no
/// instance metadata is at hand); zero-sized without the feature.
#[cfg_attr(not(feature = "async"), allow(dead_code))]
#[cfg(feature = "introspection")]
pub(crate) type ActivityRef<'a> = Option<&'a activity::ActivitySlot>;
/// A borrowed tier 1 slot for the run loop's writes (`None` where no
/// instance metadata is at hand); zero-sized without the feature.
#[cfg_attr(not(feature = "async"), allow(dead_code))]
#[cfg(not(feature = "introspection"))]
pub(crate) type ActivityRef<'a> = std::marker::PhantomData<&'a ()>;

/// End the run loop's current activity (tier 1): the end swap, and, when the
/// word it replaced carries a committed fenced kill, `Killed` recorded on the
/// exit request before anything else: before `stopped()` is decided, before
/// the startup decision, before the next receive, before panic diagnostics
/// (I9; design, "The fenced kill", step 4). Every end of every activity
/// comes here: a turn's return or panic, a status turn's end, `started()`
/// and `stopped()` returning or panicking. (The runtime drop's swap is the
/// death point's, in `actor_cleanup`.) Only the record happens here: the
/// kill's notification (the run loop's wake, which may run wakers
/// registered through `ctx.stopping()`, and the abandoned start waits) is
/// returned, and the caller runs it with [`EndNotice::notify`] after its
/// trace step and locks. Without the `introspection` feature this is
/// nothing.
#[inline]
pub(crate) fn end_activity(signal: &SignalTarget) -> EndNotice {
    #[cfg(feature = "introspection")]
    {
        EndNotice(if activity::kill_committed(signal.meta.activity().end()) {
            crate::link::kill_record(signal)
        } else {
            None
        })
    }
    #[cfg(not(feature = "introspection"))]
    {
        let _ = signal;
        EndNotice
    }
}

/// What [`end_activity`] consumed: a committed kill's notification.
#[cfg(feature = "introspection")]
#[must_use = "a consumed kill's notification must run (`notify`)"]
pub(crate) struct EndNotice(Option<crate::link::KillNotice>);

/// What [`end_activity`] consumed (nothing without `introspection`).
#[cfg(not(feature = "introspection"))]
#[must_use = "a consumed kill's notification must run (`notify`)"]
pub(crate) struct EndNotice;

impl EndNotice {
    /// Run the notification (outside trace steps and locks).
    #[inline]
    pub(crate) fn notify(self) {
        #[cfg(feature = "introspection")]
        if let Some(notice) = self.0 {
            notice.notify();
        }
    }
}

/// A new instance's tier 1 slot.
#[inline]
pub(crate) fn new_activity() -> ActivityHandle {
    #[cfg(feature = "introspection")]
    {
        activity::new_slot()
    }
    #[cfg(not(feature = "introspection"))]
    {
        NoActivity
    }
}

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Identity of an `ActorSystem`, unique in the
/// process. Every managed actor's [`ActorInfo::system`] names its system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SystemId(u64);

impl SystemId {
    #[cfg_attr(not(feature = "async"), allow(dead_code))]
    pub(crate) fn next() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(spawned_rt::ids::next(&NEXT))
    }
}

impl std::fmt::Display for SystemId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// One actor as it is now (OTP `process_info/1`). Each field is one atomic
/// load or one locked read; the fields of one `ActorInfo` are not from one
/// instant.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ActorInfo {
    pub id: ActorId,
    /// The system of a managed actor; `None` for a bare `start()`.
    pub system: Option<SystemId>,
    /// `std::any::type_name` of the actor (OTP `initial_call`).
    pub actor_type: &'static str,
    /// The start's `StartOptions::label`, replaced by `Context::set_label`
    /// (OTP 27 `proc_lib:set_label`).
    pub label: Option<Arc<str>>,
    /// The first name the actor holds in the [`registry`](crate::registry)
    /// (OTP `registered_name`): names registered through the actor's own
    /// scope or for its identity. A value stored with the plain
    /// `registry::register` is not tied to an actor and is not reported.
    pub name: Option<String>,
    pub lifecycle: Lifecycle,
    /// OTP `trap_exit`.
    pub trap_exit: bool,
    /// Live links (OTP `links`), see `ChildHandle::links`.
    pub links: usize,
    /// Monitors this actor holds on others (OTP `monitors`), see
    /// `ChildHandle::monitors`.
    pub monitors: usize,
    pub parent: Parent,
    /// The supervisor child this instance is, if any.
    pub supervisor: Option<SupervisorPosition>,
    pub placement: Placement,
    /// Live deferred reply tokens (`ReplyTo`) of this instance.
    pub deferred_outstanding: usize,
    /// Pipe-to-self jobs still running.
    pub jobs_running: usize,
    /// Tier 1 (`introspection` feature): the current or last activity.
    pub activity: Field<Activity>,
    /// Tier 1 (`introspection` feature): mailbox counters.
    pub mailbox: Field<MailboxCounts>,
}

/// A field that may not be available: compiled out, or not readable now.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Field<T> {
    Value(T),
    Unavailable(Unavailable),
}

impl<T> Field<T> {
    /// The value, if available.
    pub fn value(&self) -> Option<&T> {
        match self {
            Field::Value(value) => Some(value),
            Field::Unavailable(_) => None,
        }
    }
}

/// Why a [`Field`] has no value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unavailable {
    /// The feature that keeps it is not compiled in.
    Feature,
    /// Concurrent writes kept a consistent read from succeeding.
    ReadContended,
    /// The coarse clock had not started when the activity began.
    ClockNotStarted,
    /// Withheld (state without `Inspect`).
    Redacted,
    /// The actor is past its death point.
    Dead,
    /// The instance exists but has not published what is asked for yet (a
    /// nested supervisor still starting its children).
    Starting,
}

/// Where the actor is in its lifecycle (OTP `process_info(status)`, with
/// Spawned's vocabulary). Read from 0.8 state only: the turn phase, the exit
/// request and the final reason.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Lifecycle {
    /// `started()` has not returned.
    Starting,
    /// Between turns, waiting for a message.
    Idle,
    /// Running a turn (a handler, `exit_received`, a framework turn). The
    /// tier 0 lifecycle does not tell these apart.
    InTurn,
    /// Exit began (a reason was requested, or the run loop left); `stopped()`
    /// may be running.
    Exiting,
    /// Past the death point D. `published` is `true` once `wait_exit()` is
    /// ready (publication); between D and publication the actor's state and
    /// queued messages are being destroyed.
    Dead { reason: ExitReason, published: bool },
}

/// What started this actor and receives its exit as a parent (OTP `parent`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Parent {
    /// A bare start: no parent.
    None,
    /// `start_linked` from this actor.
    Actor(ActorId),
    /// Its `ActorSystem`: an execution group
    /// placed it, or a supervisor (then [`ActorInfo::supervisor`] is set).
    System,
}

/// A supervised instance's place in its supervisor.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SupervisorPosition {
    /// The `ChildSpec` name.
    pub child: String,
    /// 1 for the first instance of the child, one more per restart.
    pub generation: u64,
    /// Restarts of the child before this instance (`generation - 1`).
    pub restarts: u64,
}

/// Where the actor's turns run.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Placement {
    /// `tasks::Backend::Async`.
    Async,
    /// `tasks::Backend::Blocking`.
    Blocking,
    /// `tasks::Backend::Thread`.
    Thread,
    /// A threads-mode actor on its own OS thread.
    Native,
    /// An execution group of an `ActorSystem`.
    Group { name: String },
}

/// Per-actor id of an activity (tier 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TurnId(pub u64);

/// What an activity is (tier 1).
///
/// A message turn is `MessageTurn`, not `Message`: a public item named
/// `Message` beside the `Message` trait makes rustc print the trait's full
/// path in every user's trait-bound error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ActivityKind {
    Started,
    MessageTurn,
    ExitReceived,
    Status,
    Stopped,
    Idle,
}

/// Whether an async activity is inside a poll (tier 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PollState {
    InPoll { age: Duration },
    Suspended,
}

/// The current or last activity (tier 1, `introspection` feature).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Activity {
    pub kind: ActivityKind,
    pub turn: TurnId,
    pub message: Option<&'static str>,
    pub age: Field<Duration>,
    pub poll: Option<PollState>,
    pub kill_pending: bool,
}

/// Mailbox counters (tier 1, `introspection` feature).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct MailboxCounts {
    pub len: u64,
    pub accepted: u64,
    pub dequeued: u64,
    pub discarded: u64,
}

// ---------------------------------------------------------------------------
// Stall limits (read only by the watchdog)
// ---------------------------------------------------------------------------

/// An actor type's own stall limits (`Actor::STALL`, set with
/// `#[actor(stall(long_turn = "3s", long_poll = "off", long_mailbox = (5000, 500), kill_after = "30s"))]`).
/// Each limit left unset uses the watchdog's `WatchdogConfig` default; `off`
/// disables that detector for the type. Read only by the watchdog
/// (`introspection` feature); a constant, so it costs nothing otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct StallLimits {
    /// D2: one activity (turn, hook or status turn) open this long.
    pub long_turn: Limit<Duration>,
    /// D1: one poll of an async activity this long (shared async workers only).
    pub long_poll: Limit<Duration>,
    /// D4: report at `enable` queued messages, clear at `disable`.
    pub long_mailbox: Limit<(u64, u64)>,
    /// D2's fenced kill: an activity open this long is killed (`Off`: never
    /// kill this type, whatever the watchdog's `kill_after`).
    pub kill_after: Limit<Duration>,
}

/// One stall limit of an actor type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Limit<T> {
    /// The watchdog's default.
    Inherit,
    /// This detector does not apply to the type.
    Off,
    /// This limit, whatever the default.
    At(T),
}

impl<T: Copy> Limit<T> {
    /// The limit in force given the watchdog's `default` (`None`: that
    /// detector is off): the type's, else the default.
    pub fn resolve(self, default: Option<T>) -> Option<T> {
        match self {
            Limit::Inherit => default,
            Limit::Off => None,
            Limit::At(value) => Some(value),
        }
    }
}

impl StallLimits {
    /// Every limit from the watchdog's defaults.
    pub const INHERIT: Self = Self {
        long_turn: Limit::Inherit,
        long_poll: Limit::Inherit,
        long_mailbox: Limit::Inherit,
        kill_after: Limit::Inherit,
    };
    pub const fn long_turn(mut self, limit: Limit<Duration>) -> Self {
        self.long_turn = limit;
        self
    }
    pub const fn long_poll(mut self, limit: Limit<Duration>) -> Self {
        self.long_poll = limit;
        self
    }
    pub const fn long_mailbox(mut self, limit: Limit<(u64, u64)>) -> Self {
        self.long_mailbox = limit;
        self
    }
    pub const fn kill_after(mut self, limit: Limit<Duration>) -> Self {
        self.kill_after = limit;
        self
    }
}

impl Default for StallLimits {
    fn default() -> Self {
        Self::INHERIT
    }
}

// ---------------------------------------------------------------------------
// State and status (`sys:get_state`, `sys:get_status`)
// ---------------------------------------------------------------------------

/// How an actor formats its state for `get_status` (OTP 25
/// `format_status/1`). Implement it and mark the actor `#[actor(inspect)]`
/// (or set `Actor::FORMAT_STATUS` by hand); `#[actor(inspect = debug)]` uses
/// the `Debug` form instead. Without either, the state is
/// [`StateView::Redacted`]: status reports reach operators and logs, so state
/// is shown only when its actor opts in.
///
/// One trait for both modes (it does not name the mode's `Actor`).
pub trait Inspect {
    fn format_status(&self) -> String;
}

/// The state part of a [`StatusReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StateView {
    /// The actor has no formatter (`Actor::FORMAT_STATUS` is `None`).
    Redacted,
    Formatted(String),
    /// Formatted, then cut to [`MAX_STATUS_BYTES`] (at a character boundary).
    Truncated(String),
}

/// The largest formatted state a [`StatusReport`] carries.
pub const MAX_STATUS_BYTES: usize = 64 * 1024;

/// `get_status`'s answer (OTP `sys:get_status`): the actor between turns,
/// and its state as its formatter shows it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StatusReport {
    /// Sampled at the start of the status turn: the actor between turns
    /// (`Idle`, not `InTurn`).
    pub info: ActorInfo,
    pub state: StateView,
}

/// Format `actor` with its formatter, redacted without one.
pub(crate) fn state_view<A>(format: Option<fn(&A) -> String>, actor: &A) -> StateView {
    let Some(format) = format else {
        return StateView::Redacted;
    };
    let mut text = format(actor);
    if text.len() <= MAX_STATUS_BYTES {
        return StateView::Formatted(text);
    }
    let mut cut = MAX_STATUS_BYTES;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    StateView::Truncated(text)
}

/// The info a status turn reports: the actor as it was between turns.
///
/// The status turn itself is the `InTurn` the tier 0 lifecycle reads: it
/// becomes `Idle`, or `Exiting` when an exit began (a stop, a kill or an
/// untrapped signal landed while the status turn ran; the turn after it
/// will not be dispatched).
pub(crate) fn between_turns(mut info: ActorInfo, signal: &SignalTarget) -> ActorInfo {
    if info.lifecycle == Lifecycle::InTurn {
        info.lifecycle = status_lifecycle(
            crate::link::lock_request(&signal.request)
                .reason()
                .is_some(),
        );
    }
    info
}

fn status_lifecycle(exit_began: bool) -> Lifecycle {
    if exit_began {
        Lifecycle::Exiting
    } else {
        Lifecycle::Idle
    }
}

/// The body of a status turn (I4): skipped when its caller already gave up
/// (the slot is closed: the deadline passed or the receiver was dropped;
/// the slot's own arbitration decides), otherwise the callback runs under
/// its own `catch_unwind`, a panic is answered `CallbackFailed` and its
/// payload disposed of, and the turn returns normally: a caught callback
/// panic alone does not end the actor. Nothing is rolled back. The reply is
/// immediate: no deferral, no credit.
pub(crate) fn run_status<R: Send + 'static>(
    owner: &SignalTarget,
    reply: crate::reply::PendingReply<'_, crate::response::StatusAnswer<R>>,
    callback: impl FnOnce() -> R,
) {
    let id = owner.id.raw();
    // StatusAdmit: the slot check is its own step (closed: not run).
    let closed = crate::lifecycle_trace::intro_section(id, || {
        let closed = reply.is_closed();
        crate::lifecycle_trace::intro(id, "Admit", if closed { "skip" } else { "run" });
        closed
    });
    if closed {
        return;
    }
    let answer = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback)) {
        Ok(value) => Ok(value),
        Err(payload) => {
            let message = crate::error::panic_message(&*payload);
            crate::mailbox::dispose_panic(payload);
            // The caller gets `CallbackFailed`; the message is logged here,
            // with what finds the actor: its id, type and label.
            let label = owner.meta.label();
            crate::actor_cleanup::log_safely(|| {
                tracing::warn!(target: "spawned::status", actor_id = %owner.id,
                    actor_type = owner.meta.actor_type, label = label.as_deref(), error = %message,
                    "status callback failed; the actor continues");
            });
            Err(())
        }
    };
    // StatusAnswer: the reply slot's discharge in the status turn.
    crate::lifecycle_trace::intro_section(id, || {
        crate::lifecycle_trace::intro(id, "Answer", if answer.is_ok() { "ok" } else { "failed" });
        let _ = reply.reply(answer);
    });
}

// ---------------------------------------------------------------------------
// Per-actor metadata
// ---------------------------------------------------------------------------

/// The type-erased side of a running instance, read by `ChildHandle::info`
/// and the crash report: implemented by each mode's shared actor state.
pub(crate) trait Probe: Send + Sync {
    fn info(&self) -> ActorInfo;
    /// Targets of this actor's active monitors, sorted.
    fn monitors(&self) -> Vec<ActorId>;
    /// `get_status` through a type-erased handle.
    fn get_status(&self, timeout: Duration) -> crate::response::Response<StatusReport>;
}

/// Where an instance's turns run, as fixed at spawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Host {
    #[cfg_attr(not(feature = "async"), allow(dead_code))]
    Async,
    #[cfg_attr(not(feature = "async"), allow(dead_code))]
    Blocking,
    #[cfg_attr(not(feature = "async"), allow(dead_code))]
    Thread,
    Native,
    /// An execution group (the group is read from the managed scope).
    #[cfg_attr(not(feature = "async"), allow(dead_code))]
    Managed,
}

/// Introspection metadata of one instance, kept in its [`SignalTarget`] so
/// every type-erased handle reaches it. Written at spawn and by
/// `set_label`; never on send, dispatch or a turn.
pub(crate) struct Meta {
    pub(crate) actor_type: &'static str,
    pub(crate) host: Host,
    label: Mutex<Option<Arc<str>>>,
    /// The instance's shared state, set once right after it is built. Weak:
    /// the signal target outlives the instance in peers' link tables.
    probe: OnceLock<Weak<dyn Probe>>,
    /// The managed scope that adopted the instance (set once, at adoption).
    /// Weak: the scope holds the instance's handle. It keeps a released
    /// instance's system, group and supervisor position readable.
    #[cfg(feature = "async")]
    scope: OnceLock<Weak<crate::system::Scope>>,
    /// Tier 1: the run loop's activity and the mailbox counters.
    #[cfg(feature = "introspection")]
    activity: activity::Slot,
    /// The actor type's `STALL` (read by the watchdog).
    #[cfg(feature = "introspection")]
    stall: StallLimits,
}

impl Meta {
    /// `activity` is the instance's tier 1 slot, shared with its mailbox.
    pub(crate) fn new(actor_type: &'static str, host: Host, activity: ActivityHandle) -> Self {
        #[cfg(not(feature = "introspection"))]
        let NoActivity = activity;
        Self {
            actor_type,
            host,
            label: Mutex::new(None),
            probe: OnceLock::new(),
            #[cfg(feature = "async")]
            scope: OnceLock::new(),
            #[cfg(feature = "introspection")]
            activity,
            #[cfg(feature = "introspection")]
            stall: StallLimits::INHERIT,
        }
    }

    /// The actor type's stall limits (`Actor::STALL`).
    pub(crate) fn with_stall(self, stall: StallLimits) -> Self {
        #[cfg(feature = "introspection")]
        {
            Self { stall, ..self }
        }
        #[cfg(not(feature = "introspection"))]
        {
            let _ = stall;
            self
        }
    }

    #[cfg(feature = "introspection")]
    pub(crate) fn stall(&self) -> StallLimits {
        self.stall
    }

    /// The instance's activity slot for the run loop.
    #[cfg_attr(not(feature = "async"), allow(dead_code))]
    #[inline]
    pub(crate) fn activity_ref(&self) -> ActivityRef<'_> {
        #[cfg(feature = "introspection")]
        {
            Some(&self.activity)
        }
        #[cfg(not(feature = "introspection"))]
        {
            std::marker::PhantomData
        }
    }

    /// The instance's activity slot.
    #[cfg(feature = "introspection")]
    #[inline]
    pub(crate) fn activity(&self) -> &activity::ActivitySlot {
        &self.activity
    }

    #[cfg(feature = "async")]
    pub(crate) fn set_scope(&self, scope: Weak<crate::system::Scope>) {
        let _ = self.scope.set(scope);
    }

    #[cfg(feature = "async")]
    pub(crate) fn scope(&self) -> Option<Arc<crate::system::Scope>> {
        self.scope.get().and_then(Weak::upgrade)
    }

    pub(crate) fn set_probe(&self, probe: Weak<dyn Probe>) {
        let _ = self.probe.set(probe);
    }

    pub(crate) fn probe(&self) -> Option<Arc<dyn Probe>> {
        self.probe.get().and_then(Weak::upgrade)
    }

    pub(crate) fn label(&self) -> Option<Arc<str>> {
        self.label.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub(crate) fn set_label(&self, label: Arc<str>) {
        let old = self
            .label
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace(label);
        drop(old);
    }
}

impl Default for Meta {
    fn default() -> Self {
        Self::new("", Host::Native, new_activity())
    }
}

// ---------------------------------------------------------------------------
// Building an ActorInfo
// ---------------------------------------------------------------------------

/// What one read needs; each mode fills it from its shared state.
pub(crate) struct Sources<'a> {
    pub(crate) signal: &'a SignalTarget,
    pub(crate) links: &'a crate::link::LinkTable,
    /// The live registry; `None` once the instance's state is gone.
    pub(crate) replies: Option<&'a crate::reply::registry::Registry>,
    pub(crate) published: bool,
    pub(crate) monitors: usize,
    pub(crate) jobs_running: usize,
    #[cfg(feature = "async")]
    pub(crate) scope: Option<&'a crate::system::Scope>,
}

/// The `ActorInfo` of one instance. Takes the exit-request lock and the
/// link table lock in turn, never both, and runs no user code.
pub(crate) fn build(s: Sources<'_>) -> ActorInfo {
    let id = s.signal.id;
    let lifecycle = lifecycle(s.signal, s.replies, s.published);
    let links = crate::link::live_links(s.links).len();
    #[cfg(feature = "async")]
    let (system, supervisor, group) = match s.scope {
        Some(scope) => (scope.system_id(), scope.position(), scope.group().name()),
        None => (None, None, None),
    };
    #[cfg(not(feature = "async"))]
    let (system, supervisor, group): (
        Option<SystemId>,
        Option<SupervisorPosition>,
        Option<String>,
    ) = (None, None, None);
    let meta = &s.signal.meta;
    let placement = match meta.host {
        Host::Async => Placement::Async,
        Host::Blocking => Placement::Blocking,
        Host::Thread => Placement::Thread,
        Host::Native => Placement::Native,
        Host::Managed => Placement::Group {
            name: group.unwrap_or_default(),
        },
    };
    let parent = match (s.signal.parent, meta.host) {
        (Some(parent), _) => Parent::Actor(parent),
        (None, Host::Managed) => Parent::System,
        (None, _) => Parent::None,
    };
    ActorInfo {
        id,
        system,
        actor_type: meta.actor_type,
        label: meta.label(),
        name: crate::registry::name_of(id),
        lifecycle,
        trap_exit: s.signal.trap.load(std::sync::atomic::Ordering::Acquire),
        links,
        monitors: s.monitors,
        parent,
        supervisor,
        placement,
        deferred_outstanding: s.replies.map_or(0, |r| r.deferred_tokens()),
        jobs_running: s.jobs_running,
        #[cfg(feature = "introspection")]
        activity: meta.activity().activity(meta.host != Host::Native),
        #[cfg(feature = "introspection")]
        mailbox: Field::Value(meta.activity().mailbox()),
        #[cfg(not(feature = "introspection"))]
        activity: Field::Unavailable(Unavailable::Feature),
        #[cfg(not(feature = "introspection"))]
        mailbox: Field::Unavailable(Unavailable::Feature),
    }
}

/// The tier 0 lifecycle: Dead from the death point (the exit request's
/// `dead`, set in D's critical section), then the turn phase (`InTurn`),
/// then a begun exit, then phase 0 (`Starting`).
fn lifecycle(
    signal: &SignalTarget,
    replies: Option<&crate::reply::registry::Registry>,
    published: bool,
) -> Lifecycle {
    use crate::reply::turn::{EXITING, IN_TURN, IN_TURN_PENDING};
    let request = crate::link::lock_request(&signal.request);
    if request.is_dead() {
        return Lifecycle::Dead {
            reason: request.reason().cloned().unwrap_or(ExitReason::Normal),
            published,
        };
    }
    let phase = replies.map(|r| r.phase());
    if matches!(phase, Some(IN_TURN | IN_TURN_PENDING)) {
        return Lifecycle::InTurn;
    }
    if request.reason().is_some() || phase.is_some_and(|p| p >= EXITING) {
        return Lifecycle::Exiting;
    }
    if request.is_starting() {
        return Lifecycle::Starting;
    }
    Lifecycle::Idle
}

/// `info()` of an instance whose state is gone (every `ActorRef` and
/// `Context` dropped): it is past its death point.
pub(crate) fn released(
    signal: &SignalTarget,
    links: &crate::link::LinkTable,
    published: bool,
) -> ActorInfo {
    // The scope outlives the instance while its supervisor or group holds it.
    #[cfg(feature = "async")]
    let scope = signal.meta.scope();
    build(Sources {
        signal,
        links,
        replies: None,
        published,
        monitors: 0,
        jobs_running: 0,
        #[cfg(feature = "async")]
        scope: scope.as_deref(),
    })
}

// ---------------------------------------------------------------------------
// Crash reports
// ---------------------------------------------------------------------------

/// The `spawned::crash` report (OTP's `proc_lib` crash report), emitted once
/// every caller of a dying actor is answered, before its state is destroyed:
/// for an abnormal final reason that the actor itself produced (a panic, a
/// self-exit or parent exit with an abnormal reason), not for an exit an
/// untrapped signal, a kill or a runtime drop imposed on it (as in OTP, where
/// a process killed by a signal runs no code and reports nothing).
///
/// Target and field names are a contract (stable from 1.0): `actor_id`,
/// `system`, `actor_type`, `label`, `name`, `reason`, `ancestors`,
/// `generation`, `group`, `links`.
pub(crate) fn crash_report(signal: &SignalTarget, reason: &ExitReason, links: &[ActorId]) {
    let info = signal.meta.probe().map(|probe| probe.info());
    let meta = &signal.meta;
    let (system, generation, group, name, ancestors) = match &info {
        Some(info) => (
            info.system.map(|s| s.to_string()),
            info.supervisor.as_ref().map(|p| p.generation),
            match &info.placement {
                Placement::Group { name } => Some(name.clone()),
                _ => None,
            },
            info.name.clone(),
            ancestors(&info.parent, info.supervisor.as_ref()),
        ),
        None => (
            None,
            None,
            None,
            crate::registry::name_of(signal.id),
            ancestors(&signal.parent.map_or(Parent::None, Parent::Actor), None),
        ),
    };
    let label = meta.label();
    let links: Vec<String> = links.iter().map(ToString::to_string).collect();
    crate::actor_cleanup::log_safely(|| {
        tracing::error!(
            target: "spawned::crash",
            actor_id = %signal.id,
            system = system.as_deref(),
            actor_type = meta.actor_type,
            label = label.as_deref(),
            name = name.as_deref(),
            reason = %reason,
            ancestors = %ancestors,
            generation,
            group = group.as_deref(),
            links = %links.join(","),
            "crash report: actor {} ({}) exited: {reason}",
            signal.id,
            meta.actor_type,
        );
    });
}

/// OTP `$ancestors`: what started the actor, nearest first.
fn ancestors(parent: &Parent, supervisor: Option<&SupervisorPosition>) -> String {
    match (parent, supervisor) {
        (Parent::Actor(id), _) => format!("actor {id}"),
        (_, Some(position)) => format!("supervisor child {}", position.child),
        (Parent::System, None) => "system".to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_value_reads_only_values() {
        assert_eq!(Field::Value(3).value(), Some(&3));
        assert_eq!(Field::<u8>::Unavailable(Unavailable::Feature).value(), None);
    }

    #[test]
    fn label_replaces_and_meta_starts_without_probe() {
        let meta = Meta::new("T", Host::Native, new_activity());
        assert!(meta.label().is_none());
        meta.set_label("a".into());
        meta.set_label("b".into());
        assert_eq!(meta.label().as_deref(), Some("b"));
        assert!(meta.probe().is_none());
    }

    #[test]
    fn state_view_redacts_formats_and_truncates_at_a_char_boundary() {
        assert_eq!(state_view::<u8>(None, &1), StateView::Redacted);
        let short: fn(&u8) -> String = |n| format!("n={n}");
        assert_eq!(
            state_view(Some(short), &7),
            StateView::Formatted("n=7".into())
        );
        // '€' is three bytes: the limit falls inside one.
        let long: fn(&u8) -> String = |_| "€".repeat(MAX_STATUS_BYTES);
        match state_view(Some(long), &0) {
            StateView::Truncated(text) => {
                assert_eq!(text.len(), MAX_STATUS_BYTES - MAX_STATUS_BYTES % 3);
                assert!(text.chars().all(|c| c == '€'));
            }
            other => panic!("not truncated: {other:?}"),
        }
    }

    #[test]
    fn a_status_turn_reads_idle_or_exiting() {
        assert_eq!(status_lifecycle(false), Lifecycle::Idle);
        assert_eq!(status_lifecycle(true), Lifecycle::Exiting);
    }

    #[test]
    fn ancestors_name_the_nearest_starter() {
        let pos = SupervisorPosition {
            child: "w".into(),
            generation: 2,
            restarts: 1,
        };
        assert_eq!(ancestors(&Parent::None, None), "");
        assert_eq!(ancestors(&Parent::System, None), "system");
        assert_eq!(ancestors(&Parent::System, Some(&pos)), "supervisor child w");
        let id = ActorId::next();
        assert_eq!(ancestors(&Parent::Actor(id), None), format!("actor {id}"));
    }
}
