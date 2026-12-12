//! The stall watchdog (tier 1, `introspection` feature;
//! docs/design/introspection.md, "The stall watchdog").
//!
//! Four detectors, each judged by how long the watchdog has itself seen the
//! same thing, with its own clock (never the coarse stamp, decision 4):
//!
//! - **D1 long poll**: the same poll of an async activity (same turn, poll
//!   count and stamp) seen in progress for `long_poll`. Only actors polled on
//!   a shared async worker (`Backend::Async`, async and pinned groups).
//! - **D2 long turn**: the same open activity (turn, `started()`,
//!   `stopped()`, `exit_received`, status turn) for `long_turn`, every actor.
//! - **D3 starvation**: a probe task spawned on an async runtime has not run
//!   after `starvation`. Reported before it runs; one probe and one report
//!   series per runtime (by runtime identity: groups sharing a runtime and
//!   `probe_runtime` names of it are one target) at a time.
//! - **D4 long mailbox**: `len >= enable`, cleared at `len <= disable`.
//!
//! Policy: report D1, D3 and D4. Each stall is reported at its threshold,
//! again at 2x and 4x (for D4, 2x and 4x the `enable` length), and once more
//! (`Ended`) when it is over. With `kill_after` (off by default, per type
//! with `StallLimits::kill_after`), D2 adds the **fenced kill** (I9): an
//! activity the watchdog itself has seen open for `kill_after` is killed by
//! one CAS on its activity word, which commits only if that same activity is
//! still open; a failed CAS has no effect and is reported `KillSkipped`. A
//! committed kill is recorded as `Killed` through the ordinary kill path,
//! and whichever of that record and the activity's own end comes first makes
//! the final reason `Killed` (the run loop's end swap returns the bit). Like
//! any kill it never preempts the activity (L3): the actor ends `Killed` when
//! it returns. A long poll (D1) is never killed: it can be legitimate work.
//!
//! Reads are out of band (I1): activity words and mailbox counters, in
//! `ActorId` order, with no waker, no user code and no scheduling decision,
//! so a simulated run's tape is the same with or without a report-only
//! [`Watchdog::check_now`]. A kill-capable check changes the run, and
//! replays identically for the same seed and script (I12).
//!
//! [`Watchdog::start`] runs a sampling thread and a delivery thread (OS
//! threads, so they work when every runtime worker is blocked). Sampling
//! pushes reports into a bounded channel; delivery emits the
//! `spawned::stall` events, counts metrics and writes dumps. A blocked
//! delivery (a stuck `tracing` subscriber, a full disk) never stops
//! sampling: reports past the channel are dropped and counted.

use super::activity::{clock, Kind, Read};
use super::{ActivityKind, Host, PollState, StallLimits, SystemId, TurnId};
use crate::child_handle::{ActorId, ChildHandle};
use crate::Instant;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// The watchdog's limits and threads. `None` disables a detector; an actor
/// type's [`StallLimits`] overrides the defaults. Build with
/// `WatchdogConfig::new()` and the setters. A zero duration is taken as
/// 1 ms, and a mailbox limit as `enable >= 1`, `disable < enable`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct WatchdogConfig {
    /// How often the sampling thread looks (default 50 ms). Detection takes
    /// up to two samples past a threshold.
    pub sample_every: Duration,
    /// D1 (default 100 ms).
    pub long_poll: Option<Duration>,
    /// D2 (default 10 s).
    pub long_turn: Option<Duration>,
    /// D4: `(enable, disable)` queued messages (default 10 000 and 1 000).
    pub long_mailbox: Option<(u64, u64)>,
    /// D3 (default 250 ms). Not under the simulator.
    pub starvation: Option<Duration>,
    /// The fenced kill (default `None`: off): an activity the watchdog has
    /// itself seen open this long is killed, for D2 (long turns) only. The
    /// actor ends `Killed` when the activity returns (a kill never preempts,
    /// L3), without `stopped()` unless `stopped()` is the activity.
    pub kill_after: Option<Duration>,
    /// Write a process snapshot (JSON) here when a stall is reported: at
    /// most one file a second, the newest 16 kept.
    pub dump_dir: Option<std::path::PathBuf>,
    /// Reports waiting for delivery before new ones are dropped (default
    /// 1024).
    pub report_capacity: usize,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            sample_every: Duration::from_millis(50),
            long_poll: Some(Duration::from_millis(100)),
            long_turn: Some(Duration::from_secs(10)),
            long_mailbox: Some((10_000, 1_000)),
            starvation: Some(Duration::from_millis(250)),
            kill_after: None,
            dump_dir: None,
            report_capacity: 1024,
        }
    }
}

impl WatchdogConfig {
    /// The defaults.
    pub fn new() -> Self {
        Self::default()
    }
    pub fn sample_every(mut self, every: Duration) -> Self {
        self.sample_every = every;
        self
    }
    pub fn long_poll(mut self, limit: Option<Duration>) -> Self {
        self.long_poll = limit;
        self
    }
    pub fn long_turn(mut self, limit: Option<Duration>) -> Self {
        self.long_turn = limit;
        self
    }
    pub fn long_mailbox(mut self, limit: Option<(u64, u64)>) -> Self {
        self.long_mailbox = limit;
        self
    }
    pub fn starvation(mut self, limit: Option<Duration>) -> Self {
        self.starvation = limit;
        self
    }
    /// The fenced kill's threshold (`None`: never kill).
    pub fn kill_after(mut self, limit: Option<Duration>) -> Self {
        self.kill_after = limit;
        self
    }
    pub fn dump_dir(mut self, dir: Option<std::path::PathBuf>) -> Self {
        self.dump_dir = dir;
        self
    }
    pub fn report_capacity(mut self, capacity: usize) -> Self {
        self.report_capacity = capacity;
        self
    }
}

/// Which detector a [`StallReport`] comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Detector {
    /// D1: one poll blocked a shared async worker.
    LongPoll,
    /// D2: one activity stayed open.
    LongTurn,
    /// D4: the mailbox passed its limit.
    LongMailbox,
    /// D3: a probe task on an async runtime did not run.
    Starvation,
}

impl Detector {
    /// The `detector` field of the `spawned::stall` event.
    pub fn as_str(self) -> &'static str {
        match self {
            Detector::LongPoll => "long_poll",
            Detector::LongTurn => "long_turn",
            Detector::LongMailbox => "long_mailbox",
            Detector::Starvation => "starvation",
        }
    }
}

/// What a [`StallReport`] says happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReportAction {
    /// The stall passed its threshold (again at 2x and 4x).
    Reported,
    /// A reported stall is over: the activity ended, the poll returned, the
    /// mailbox drained, the probe ran, the actor is gone, or the runtime is
    /// no longer probed (its group retired, or `remove_probe`).
    Ended,
    /// D2 with `kill_after`: the fenced kill committed on the open activity
    /// the report names; the actor ends `Killed` when it returns.
    KillCommitted,
    /// D2 with `kill_after`: the kill was due but its CAS failed (the
    /// activity ended or another began first, a kill was already committed,
    /// or the actor is past its death point). Nothing was done.
    KillSkipped,
}

impl ReportAction {
    pub fn as_str(self) -> &'static str {
        match self {
            ReportAction::Reported => "reported",
            ReportAction::Ended => "ended",
            ReportAction::KillCommitted => "kill_committed",
            ReportAction::KillSkipped => "kill_skipped",
        }
    }
}

/// One watchdog finding. Actor fields are `None` for starvation, which names
/// a runtime in `group` and, for a system's group, its system in `system`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StallReport {
    pub detector: Detector,
    pub action: ReportAction,
    pub actor_id: Option<ActorId>,
    pub system: Option<SystemId>,
    pub actor_type: Option<&'static str>,
    pub label: Option<Arc<str>>,
    /// The activity (D1, D2).
    pub kind: Option<ActivityKind>,
    /// The message type of a message or `exit_received` turn.
    pub message: Option<&'static str>,
    pub turn: Option<TurnId>,
    /// How long the watchdog itself has seen the stall (from its first
    /// sighting; for `Ended`, until its last).
    pub observed: Duration,
    /// The activity's age by its coarse stamp, when the clock had started.
    pub stamp_age: Option<Duration>,
    /// The current poll's age by its stamp (D1).
    pub poll: Option<Duration>,
    /// The actor's execution group, or the probed runtime's names (D3):
    /// `group`, `group#shard` for a pinned group's shard, or the
    /// `probe_runtime` name, joined with `", "` when several name one
    /// runtime. With D3, `system` is set when every group naming the runtime
    /// is of one system.
    pub group: Option<String>,
    pub mailbox_len: Option<u64>,
    /// The threshold this report passed (1, 2 or 4 times the limit; for D4,
    /// times the `enable` length); 0 for `Ended`.
    pub multiple: u32,
}

/// Why [`Watchdog::start`] refused.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WatchdogError {
    /// Another started watchdog is running in this process.
    AlreadyRunning,
    /// A previous watchdog's delivery thread has not exited: it has been
    /// inside one delivery (a `tracing` subscriber or a dump write) for
    /// `blocked_for`, or, with `blocked_for` zero, it is still draining its
    /// queued reports. No new thread is started, so blocked threads cannot
    /// accumulate; retry later.
    DeliveryStuck { blocked_for: Duration },
    /// The OS refused a thread.
    Spawn(String),
}

impl std::fmt::Display for WatchdogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WatchdogError::AlreadyRunning => write!(f, "a stall watchdog is already running"),
            WatchdogError::DeliveryStuck { blocked_for } => write!(
                f,
                "the previous watchdog's delivery thread has been blocked for {blocked_for:?}"
            ),
            WatchdogError::Spawn(error) => write!(f, "watchdog thread could not start: {error}"),
        }
    }
}

impl std::error::Error for WatchdogError {}

/// Counters of a watchdog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct WatchdogStats {
    /// Sampling passes so far.
    pub passes: u64,
    /// Reports produced (each is delivered or dropped).
    pub reports: u64,
    /// Reports dropped because delivery was behind.
    pub reports_dropped: u64,
    /// Fenced kills committed (`kill_after`).
    pub kills: u64,
    /// Fenced kills due whose CAS failed.
    pub kills_skipped: u64,
}

// ---------------------------------------------------------------------------
// The watchdog
// ---------------------------------------------------------------------------

/// A stall watchdog. [`Watchdog::start`] samples on its own threads until
/// dropped; [`Watchdog::manual`] samples only when [`check_now`] is called
/// (the simulator's form: no threads, virtual time).
///
/// [`check_now`]: Watchdog::check_now
pub struct Watchdog {
    shared: Arc<Shared>,
    #[cfg(not(spawned_sim))]
    threads: Option<threads::Threads>,
}

struct Shared {
    sampler: Mutex<Sampler>,
    stats: Mutex<WatchdogStats>,
}

impl std::fmt::Debug for Watchdog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watchdog")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl Watchdog {
    /// A watchdog without threads: each [`check_now`](Self::check_now) is
    /// one sampling pass, and its reports are returned (and emitted as
    /// `spawned::stall` events on the calling thread). Several may exist.
    pub fn manual(config: WatchdogConfig) -> Self {
        clock::ensure_started();
        Self {
            shared: Arc::new(Shared {
                sampler: Mutex::new(Sampler::new(config)),
                stats: Mutex::new(WatchdogStats::default()),
            }),
            #[cfg(not(spawned_sim))]
            threads: None,
        }
    }

    /// Start the sampling and delivery threads. At most one started watchdog
    /// per process. Not available under the simulator (use
    /// [`manual`](Self::manual)).
    #[cfg(not(spawned_sim))]
    pub fn start(config: WatchdogConfig) -> Result<Self, WatchdogError> {
        let mut watchdog = Self::manual(config.clone());
        watchdog.threads = Some(threads::Threads::start(
            config,
            Arc::clone(&watchdog.shared),
        )?);
        Ok(watchdog)
    }

    /// Probe `runtime` for starvation (D3) under `name` (replacing an
    /// earlier runtime of that name), besides the async groups of every live
    /// `ActorSystem`, which are probed automatically (until a completed
    /// shutdown retires them). A runtime that is also a group's, or added
    /// under several names, is still probed once. A runtime that shuts down
    /// must be removed with [`remove_probe`](Self::remove_probe).
    #[cfg(all(feature = "async", not(spawned_sim)))]
    pub fn probe_runtime(&self, runtime: spawned_rt::tasks::Handle, name: &str) {
        lock(&self.shared.sampler)
            .probes
            .add_extra(name.to_string(), runtime);
    }

    /// Stop probing a runtime added with [`probe_runtime`](Self::probe_runtime);
    /// whether it was probed. A probed runtime that shut down would
    /// otherwise be reported as starved for good.
    #[cfg(all(feature = "async", not(spawned_sim)))]
    pub fn remove_probe(&self, name: &str) -> bool {
        lock(&self.shared.sampler).probes.remove_extra(name)
    }

    /// One sampling pass over every actor and runtime, now; returns its
    /// reports. A started watchdog also delivers them. Report-only unless
    /// the config sets `kill_after` (or a type sets its own): then a due
    /// long turn is killed in this pass (`KillCommitted`).
    pub fn check_now(&self) -> Vec<StallReport> {
        self.pass(None)
    }

    /// [`check_now`](Self::check_now) for the actors of one system (and no
    /// starvation probes): what multi-node simulations use.
    pub fn check_now_for(&self, system: SystemId) -> Vec<StallReport> {
        self.pass(Some(system))
    }

    pub fn stats(&self) -> WatchdogStats {
        *lock(&self.shared.stats)
    }

    fn pass(&self, only: Option<SystemId>) -> Vec<StallReport> {
        let (reports, kills) = run_pass(&self.shared, only);
        // After the sampler lock: a woken waker may even call `check_now`
        // again.
        notify_all(kills);
        #[cfg(not(spawned_sim))]
        if let Some(threads) = &self.threads {
            threads.deliver(&self.shared, &reports);
            return reports;
        }
        for report in &reports {
            emit(report);
        }
        reports
    }
}

/// Run the notifications of the kills one pass recorded. They run user code
/// (wakers registered through `Context::stopping()`), so each is isolated:
/// guarded against a panic ([`KillNotice::notify`]) and, outside the
/// simulator, on a short-lived thread of its own, so a waker that blocks
/// holds back neither sampling, the watchdog's drop, `check_now`'s caller,
/// nor another actor's notice. The threads are bounded by the kills: one per
/// committed kill, and an activity is killed at most once (after being seen
/// open for `kill_after`). A notice whose thread cannot be spawned runs on
/// the calling thread rather than be lost. Under the simulator (no threads)
/// they run on the calling thread, in `ActorId` order, each guarded.
///
/// [`KillNotice::notify`]: crate::link::KillNotice::notify
fn notify_all(kills: Vec<crate::link::KillNotice>) {
    for notice in kills {
        #[cfg(not(spawned_sim))]
        {
            let notice = Arc::new(Mutex::new(Some(notice)));
            let handed = Arc::clone(&notice);
            let spawned = std::thread::Builder::new()
                .name("spawned-watchdog-kill".into())
                .spawn(move || {
                    if let Some(notice) = lock(&handed).take() {
                        notice.notify();
                    }
                });
            if spawned.is_err() {
                if let Some(notice) = lock(&notice).take() {
                    notice.notify();
                }
            }
        }
        #[cfg(spawned_sim)]
        notice.notify();
    }
}

/// One pass; returns its reports and the notifications of the kills it
/// recorded, which the caller runs outside the sampler lock and off the
/// sampling thread (they may run user wakers registered through
/// `Context::stopping()`).
fn run_pass(
    shared: &Shared,
    only: Option<SystemId>,
) -> (Vec<StallReport>, Vec<crate::link::KillNotice>) {
    let (reports, kills) = {
        let mut sampler = lock(&shared.sampler);
        let reports = sampler.pass(Instant::now(), only);
        (reports, std::mem::take(&mut sampler.kills))
    };
    let mut stats = lock(&shared.stats);
    stats.passes += 1;
    stats.reports += reports.len() as u64;
    for report in &reports {
        match report.action {
            ReportAction::KillCommitted => stats.kills += 1,
            ReportAction::KillSkipped => stats.kills_skipped += 1,
            _ => {}
        }
    }
    drop(stats);
    #[cfg(feature = "metrics")]
    for report in &reports {
        match report.action {
            ReportAction::Reported => {
                crate::metrics::watchdog(detector_index(report.detector), false)
            }
            ReportAction::KillCommitted => crate::metrics::watchdog_kill(true),
            ReportAction::KillSkipped => crate::metrics::watchdog_kill(false),
            ReportAction::Ended => {}
        }
    }
    (reports, kills)
}

#[cfg(feature = "metrics")]
fn detector_index(detector: Detector) -> u8 {
    match detector {
        Detector::LongPoll => 0,
        Detector::LongTurn => 1,
        Detector::LongMailbox => 2,
        Detector::Starvation => 3,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// The `spawned::stall` event (target and fields are a contract).
fn emit(report: &StallReport) {
    let ms = |d: Option<Duration>| d.map(|d| d.as_millis() as u64);
    crate::actor_cleanup::log_safely(|| {
        tracing::warn!(
            target: "spawned::stall",
            detector = report.detector.as_str(),
            action = report.action.as_str(),
            actor_id = report.actor_id.map(|id| id.to_string()),
            system = report.system.map(|id| id.to_string()),
            actor_type = report.actor_type,
            label = report.label.as_deref(),
            kind = report.kind.map(|k| format!("{k:?}")),
            message = report.message,
            turn = report.turn.map(|t| t.0),
            observed_ms = report.observed.as_millis() as u64,
            stamp_age_ms = ms(report.stamp_age),
            poll_ms = ms(report.poll),
            group = report.group.as_deref(),
            mailbox_len = report.mailbox_len,
            multiple = report.multiple,
            "stall {} {}: {}",
            report.detector.as_str(),
            report.action.as_str(),
            match (report.actor_type, &report.group) {
                (Some(actor_type), _) => actor_type,
                (None, Some(group)) => group.as_str(),
                (None, None) => "",
            },
        );
    });
}

// ---------------------------------------------------------------------------
// Sampling
// ---------------------------------------------------------------------------

/// A stall being watched: when the watchdog first saw it and how many
/// thresholds it has reported (0 none, then 1x, 2x, 4x).
#[derive(Debug, Clone, Copy)]
struct Watch<K> {
    key: K,
    first: Instant,
    last: Instant,
    reported: u8,
}

impl<K: PartialEq + Copy> Watch<K> {
    fn new(key: K, now: Instant) -> Self {
        Self {
            key,
            first: now,
            last: now,
            reported: 0,
        }
    }

    /// The next multiple this stall reports at, if `observed` has passed it.
    fn due(&mut self, limit: Duration, now: Instant) -> Option<u32> {
        self.last = now;
        if self.reported >= 3 {
            return None;
        }
        let multiple = 1u32 << self.reported;
        let observed = now.saturating_duration_since(self.first);
        (observed >= limit.saturating_mul(multiple)).then(|| {
            self.reported += 1;
            multiple
        })
    }

    fn observed(&self) -> Duration {
        self.last.saturating_duration_since(self.first)
    }
}

/// Who a stall is about, kept from its first report so that its `Ended`
/// report names the actor too (it may be gone by then).
#[derive(Debug, Clone, Default)]
struct Who {
    system: Option<SystemId>,
    actor_type: Option<&'static str>,
    label: Option<Arc<str>>,
    group: Option<String>,
}

#[derive(Default)]
struct Seen {
    /// The actor's system, read when it was first sampled (it cannot be read
    /// once the actor has left the table).
    system: Option<SystemId>,
    /// The open activity: its turn id and kind (a new activity always takes a
    /// new turn id; the kind guards the saturated maximum).
    turn: Option<Watch<(u64, Kind)>>,
    /// The running poll: `(turn, poll word)`.
    poll: Option<Watch<(u64, u64)>>,
    /// The mailbox is over its limit since this sighting.
    mailbox: Option<Watch<()>>,
    /// The open activity a fenced kill was attempted on (once per activity).
    kill_tried: Option<(u64, Kind)>,
    /// The open activity and the instant right after the watchdog's first
    /// read that saw it open: the start of its kill eligibility (I9: the
    /// watchdog itself has seen it open for `kill_after`).
    kill_since: Option<((u64, Kind), Instant)>,
    /// Set by the first report of any detector.
    who: Option<Who>,
}

pub(super) struct Sampler {
    config: WatchdogConfig,
    actors: BTreeMap<ActorId, Seen>,
    probes: probes::Probes,
    /// This watchdog, for the trace's one-watchdog rule
    /// (`lifecycle_trace::intro_watchdog`).
    id: u64,
    /// The notifications of kills recorded in this pass, taken by
    /// [`run_pass`] and run outside the sampler lock.
    pub(super) kills: Vec<crate::link::KillNotice>,
}

/// One actor in one pass.
struct Context<'a> {
    handle: &'a ChildHandle,
    read: &'a Read,
    /// Its turns are futures: its activity has a poll state.
    has_poll_state: bool,
    /// With a kill policy: instants right before and right after `read`.
    read_window: Option<(Instant, Instant)>,
    /// D1 applies: its polls run on a shared async worker.
    d1_applies: bool,
    /// The sampling watchdog's id (trace recording).
    watchdog: u64,
}

/// A usable config: zero durations become 1 ms; a mailbox limit gets
/// `0 < enable` and `disable < enable`, so it cannot flap.
fn normalized(mut config: WatchdogConfig) -> WatchdogConfig {
    let floor = |d: Option<Duration>| d.map(|d| d.max(Duration::from_millis(1)));
    config.long_poll = floor(config.long_poll);
    config.long_turn = floor(config.long_turn);
    config.starvation = floor(config.starvation);
    config.kill_after = floor(config.kill_after);
    config.long_mailbox = config.long_mailbox.map(|(enable, disable)| {
        let enable = enable.max(1);
        (enable, disable.min(enable - 1))
    });
    config
}

impl Sampler {
    pub(super) fn new(config: WatchdogConfig) -> Self {
        Self {
            config: normalized(config),
            actors: BTreeMap::new(),
            probes: probes::Probes::default(),
            id: {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            },
            kills: Vec::new(),
        }
    }

    pub(super) fn pass(&mut self, now: Instant, only: Option<SystemId>) -> Vec<StallReport> {
        let mut reports = Vec::new();
        // In `ActorId` order (the table sorts its listing).
        let handles = super::table::all();
        let mut listed = Vec::with_capacity(handles.len());
        for handle in &handles {
            let meta = &handle.signal_target().meta;
            let known = self.actors.get(&handle.id()).map(|seen| seen.system);
            let system = known.unwrap_or_else(|| system_of(handle));
            if only.is_some_and(|only| system != Some(only)) {
                continue;
            }
            listed.push(handle.id());
            // Under a kill policy the read is timed on both sides: kill
            // eligibility is measured between reads, never from the pass's
            // start (a pass can be delayed after it took `now`).
            let kill_policy = meta
                .stall()
                .kill_after
                .resolve(self.config.kill_after)
                .is_some();
            let before = kill_policy.then(Instant::now);
            // A contended read keeps the previous observation. Under a kill
            // policy the read is the fenced kill's observation
            // (`Introspection.tla` `Observe`), one trace step.
            let read = if kill_policy {
                observe(handle, self.id)
            } else {
                meta.activity().read()
            };
            let Some(read) = read else {
                continue;
            };
            let read_window = before.map(|before| (before, Instant::now()));
            let seen = self.actors.entry(handle.id()).or_insert_with(|| Seen {
                system,
                ..Seen::default()
            });
            let cx = Context {
                handle,
                read: &read,
                has_poll_state: meta.host != Host::Native,
                read_window,
                d1_applies: polls_on_shared_worker(handle),
                watchdog: self.id,
            };
            sample_actor(
                &self.config,
                meta.stall(),
                seen,
                &cx,
                now,
                &mut reports,
                &mut self.kills,
            );
        }
        debug_assert!(
            listed.windows(2).all(|w| w[0] < w[1]),
            "the table lists in id order"
        );
        // Actors gone since the last pass (published) end their stalls. A
        // pass for one system ends only that system's actors.
        let gone: Vec<ActorId> = self
            .actors
            .iter()
            .filter(|(id, seen)| {
                listed.binary_search(id).is_err()
                    && only.is_none_or(|only| seen.system == Some(only))
            })
            .map(|(id, _)| *id)
            .collect();
        for id in gone {
            if let Some(seen) = self.actors.remove(&id) {
                end_all(id, seen, now, &mut reports);
            }
        }
        if only.is_none() {
            if let Some(limit) = self.config.starvation {
                self.probes.pass(limit, now, &mut reports);
            }
        }
        reports
    }
}

fn system_of(handle: &ChildHandle) -> Option<SystemId> {
    #[cfg(feature = "async")]
    {
        handle
            .signal_target()
            .meta
            .scope()
            .and_then(|scope| scope.system_id())
    }
    #[cfg(not(feature = "async"))]
    {
        let _ = handle;
        None
    }
}

fn group_of(handle: &ChildHandle) -> Option<String> {
    #[cfg(feature = "async")]
    {
        handle
            .signal_target()
            .meta
            .scope()
            .and_then(|scope| scope.group().name())
    }
    #[cfg(not(feature = "async"))]
    {
        let _ = handle;
        None
    }
}

/// D1 applies to actors whose polls run on a shared async worker.
fn polls_on_shared_worker(handle: &ChildHandle) -> bool {
    match handle.signal_target().meta.host {
        Host::Async => true,
        #[cfg(feature = "async")]
        Host::Managed => handle
            .signal_target()
            .meta
            .scope()
            .and_then(|scope| scope.group().profile())
            .is_some_and(|profile| {
                !matches!(profile, crate::system::ExecutionProfile::ThreadPool { .. })
            }),
        _ => false,
    }
}

fn sample_actor(
    config: &WatchdogConfig,
    limits: StallLimits,
    seen: &mut Seen,
    cx: &Context<'_>,
    now: Instant,
    reports: &mut Vec<StallReport>,
    kills: &mut Vec<crate::link::KillNotice>,
) {
    let read = cx.read;
    let id = cx.handle.id();
    let message_kind = matches!(read.kind(), Kind::MessageTurn | Kind::ExitReceived);

    // D2: the same open activity.
    let open = read.is_open().then(|| (read.turn(), read.kind()));
    match (seen.turn, open) {
        (Some(watch), Some(key)) if watch.key == key => {}
        (previous, _) => {
            if let Some(mut watch) = previous.filter(|w| w.reported > 0) {
                watch.last = now;
                let end = ended(
                    Detector::LongTurn,
                    id,
                    &seen.who,
                    watch.observed(),
                    Some(watch.key.0),
                );
                reports.push(end);
            }
            seen.turn = open.map(|key| Watch::new(key, now));
        }
    }
    if let (Some(watch), Some(limit)) = (
        seen.turn.as_mut(),
        limits.long_turn.resolve(config.long_turn),
    ) {
        if let Some(multiple) = watch.due(limit, now) {
            let observed = watch.observed();
            let report = report(
                Detector::LongTurn,
                cx,
                message_kind,
                observed,
                multiple,
                None,
            );
            reports.push(remember(&mut seen.who, report));
        }
    }

    // D2's fenced kill (design, "The fenced kill"): eligible once the
    // watchdog itself has seen this open activity for `kill_after`: from
    // right after the first read that saw it open to right before this
    // read, which saw it again (the stamp and the pass's start never
    // decide); one CAS, once per activity.
    let kill_after = limits.kill_after.resolve(config.kill_after);
    match (open, kill_after, cx.read_window) {
        (Some(key), Some(kill_after), Some((before, after))) => {
            let since = match seen.kill_since {
                Some((seen_key, since)) if seen_key == key => since,
                _ => {
                    seen.kill_since = Some((key, after));
                    after
                }
            };
            let observed = before.saturating_duration_since(since);
            if seen.kill_tried != Some(key) && observed >= kill_after {
                seen.kill_tried = Some(key);
                let committed = fenced_kill(cx.handle, read, kills, cx.watchdog);
                let mut report = report(Detector::LongTurn, cx, message_kind, observed, 0, None);
                report.action = if committed {
                    ReportAction::KillCommitted
                } else {
                    ReportAction::KillSkipped
                };
                reports.push(remember(&mut seen.who, report));
            }
        }
        _ => seen.kill_since = None,
    }

    // D1: the same poll, still running.
    let poll = if cx.d1_applies {
        read.open_poll().map(|word| (read.turn(), word))
    } else {
        None
    };
    match (seen.poll, poll) {
        (Some(watch), Some(key)) if watch.key == key => {}
        (previous, _) => {
            if let Some(mut watch) = previous.filter(|w| w.reported > 0) {
                watch.last = now;
                let end = ended(
                    Detector::LongPoll,
                    id,
                    &seen.who,
                    watch.observed(),
                    Some(watch.key.0),
                );
                reports.push(end);
            }
            seen.poll = poll.map(|key| Watch::new(key, now));
        }
    }
    if let (Some(watch), Some(limit)) = (
        seen.poll.as_mut(),
        limits.long_poll.resolve(config.long_poll),
    ) {
        if let Some(multiple) = watch.due(limit, now) {
            let observed = watch.observed();
            let report = report(
                Detector::LongPoll,
                cx,
                message_kind,
                observed,
                multiple,
                None,
            );
            reports.push(remember(&mut seen.who, report));
        }
    }

    // D4: hysteresis between enable and disable; reported when the length
    // first reaches `enable`, again at 2x and 4x `enable` (the highest
    // multiple newly reached, once a pass), ended at `disable`.
    let mailbox = limits.long_mailbox.resolve(config.long_mailbox);
    let len = cx.handle.signal_target().meta.activity().mailbox().len;
    match (seen.mailbox.as_mut(), mailbox) {
        (Some(watch), limit) if limit.is_none_or(|(_, disable)| len <= disable) => {
            watch.last = now;
            let mut end = ended(Detector::LongMailbox, id, &seen.who, watch.observed(), None);
            end.mailbox_len = Some(len);
            reports.push(end);
            seen.mailbox = None;
        }
        (_, Some((enable, _))) if len >= enable => {
            let watch = seen.mailbox.get_or_insert_with(|| Watch::new((), now));
            watch.last = now;
            if let Some(multiple) = mailbox_due(watch, enable, len) {
                let observed = watch.observed();
                let report = report(
                    Detector::LongMailbox,
                    cx,
                    message_kind,
                    observed,
                    multiple,
                    Some(len),
                );
                reports.push(remember(&mut seen.who, report));
            }
        }
        (Some(watch), _) => watch.last = now,
        (None, _) => {}
    }
}

/// A kill-capable read of the actor's activity word: one trace step
/// (`Introspection.tla` `Observe`), so the run loop's begins and ends are
/// ordered around it in a recorded trace.
fn observe(handle: &ChildHandle, watchdog: u64) -> Option<Read> {
    use crate::lifecycle_trace as trace;
    let target = handle.signal_target();
    let id = target.id.raw();
    trace::intro_section(id, || {
        let read = target.meta.activity().read();
        if read.is_some() {
            trace::intro_watchdog(id, watchdog, "Observe", "");
        }
        read
    })
}

/// Failpoint `watchdog.before_cas` (error path): wait, at most 10 s, until
/// the observed activity has ended or the actor died, so the end swap wins
/// the race deterministically.
#[cfg(feature = "failpoints")]
fn wait_until_moved(target: &crate::link::SignalTarget, read: &Read) {
    let observed = read.word & !super::activity::word::KILL;
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < until {
        match target.meta.activity().read() {
            Some(now) if now.word & !super::activity::word::KILL == observed => {}
            _ => return,
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The fenced kill on the activity `read` observed: the commit CAS, then,
/// only if it succeeded, `Killed` recorded through the ordinary kill path
/// (idempotent; inert past D), its notification pushed to `kills` (run by
/// the caller outside the sampler lock and off the sampling thread). Two
/// trace steps, never one critical section, so the race with the run
/// loop's end swap stays observable (`Introspection.tla` `KillCas` /
/// `KillCasFail`, then `KillRecord`; the read it acts on was the
/// `Observe` step, [`observe`]). Returns whether it committed.
fn fenced_kill(
    handle: &ChildHandle,
    read: &Read,
    kills: &mut Vec<crate::link::KillNotice>,
    watchdog: u64,
) -> bool {
    use crate::lifecycle_trace as trace;
    let target = handle.signal_target();
    let id = target.id.raw();
    fail_point!("watchdog.before_cas" => wait_until_moved(target, read));
    let committed = trace::intro_section(id, || {
        let committed = target.meta.activity().commit_kill(read).is_ok();
        trace::intro_watchdog(id, watchdog, "Cas", if committed { "ok" } else { "fail" });
        committed
    });
    if committed {
        trace::intro_section(id, || {
            kills.extend(crate::link::kill_record(target));
            trace::intro_watchdog(id, watchdog, "Record", "");
        });
    }
    committed
}

/// The highest of 1x, 2x and 4x `enable` that `len` reaches and `watch` has
/// not reported, marking it (and the lower ones) reported.
fn mailbox_due(watch: &mut Watch<()>, enable: u64, len: u64) -> Option<u32> {
    let reached = (0u8..3)
        .rev()
        .find(|&step| enable.checked_mul(1 << step).is_some_and(|at| len >= at))?;
    (reached >= watch.reported).then(|| {
        watch.reported = reached + 1;
        1u32 << reached
    })
}

/// Keep who a report is about for the stall's `Ended` report.
fn remember(who: &mut Option<Who>, report: StallReport) -> StallReport {
    who.get_or_insert_with(|| Who {
        system: report.system,
        actor_type: report.actor_type,
        label: report.label.clone(),
        group: report.group.clone(),
    });
    report
}

/// Every reported stall of an actor that is gone ends.
fn end_all(id: ActorId, seen: Seen, now: Instant, reports: &mut Vec<StallReport>) {
    let who = &seen.who;
    if let Some(mut watch) = seen.turn.filter(|w| w.reported > 0) {
        watch.last = now;
        reports.push(ended(
            Detector::LongTurn,
            id,
            who,
            watch.observed(),
            Some(watch.key.0),
        ));
    }
    if let Some(mut watch) = seen.poll.filter(|w| w.reported > 0) {
        watch.last = now;
        reports.push(ended(
            Detector::LongPoll,
            id,
            who,
            watch.observed(),
            Some(watch.key.0),
        ));
    }
    if let Some(mut watch) = seen.mailbox {
        watch.last = now;
        reports.push(ended(
            Detector::LongMailbox,
            id,
            who,
            watch.observed(),
            None,
        ));
    }
}

fn report(
    detector: Detector,
    cx: &Context<'_>,
    message_kind: bool,
    observed: Duration,
    multiple: u32,
    mailbox_len: Option<u64>,
) -> StallReport {
    let meta = &cx.handle.signal_target().meta;
    let activity = cx.read.activity(cx.has_poll_state);
    let open = cx.read.is_open();
    StallReport {
        detector,
        action: ReportAction::Reported,
        actor_id: Some(cx.handle.id()),
        system: system_of(cx.handle),
        actor_type: Some(meta.actor_type),
        label: meta.label(),
        kind: open.then_some(activity.kind),
        message: if message_kind { activity.message } else { None },
        turn: open.then_some(activity.turn),
        observed,
        stamp_age: if open {
            activity.age.value().copied()
        } else {
            None
        },
        poll: match activity.poll {
            Some(PollState::InPoll { age }) => Some(age),
            _ => None,
        },
        group: group_of(cx.handle),
        mailbox_len: Some(mailbox_len.unwrap_or_else(|| meta.activity().mailbox().len)),
        multiple,
    }
}

fn ended(
    detector: Detector,
    id: ActorId,
    who: &Option<Who>,
    observed: Duration,
    turn: Option<u64>,
) -> StallReport {
    let who = who.clone().unwrap_or_default();
    StallReport {
        detector,
        action: ReportAction::Ended,
        actor_id: Some(id),
        system: who.system,
        actor_type: who.actor_type,
        label: who.label,
        kind: None,
        message: None,
        turn: turn.map(TurnId),
        observed,
        stamp_age: None,
        poll: None,
        group: who.group,
        mailbox_len: None,
        multiple: 0,
    }
}

// ---------------------------------------------------------------------------
// Starvation probes (D3)
// ---------------------------------------------------------------------------

mod probes {
    use super::*;
    #[cfg(all(feature = "async", not(spawned_sim)))]
    use spawned_rt::tasks::{Handle, RuntimeId};
    #[cfg(all(feature = "async", not(spawned_sim)))]
    use std::collections::HashMap;
    #[cfg(all(feature = "async", not(spawned_sim)))]
    use std::sync::atomic::{AtomicBool, Ordering};

    /// One name of a probed runtime: a system's group (by system, so equal
    /// group names in two systems, or a system replaced by a new one, never
    /// share a target; a pinned group's shard by index, so no group name can
    /// collide with another group's shard) or one added with
    /// `probe_runtime`.
    #[cfg(all(feature = "async", not(spawned_sim)))]
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
    enum Registration {
        Group {
            system: SystemId,
            name: String,
            shard: Option<usize>,
        },
        Extra(String),
    }

    #[cfg(all(feature = "async", not(spawned_sim)))]
    impl Registration {
        /// `group`, `group#shard`, or the `probe_runtime` name.
        fn display(&self) -> String {
            match self {
                Registration::Group {
                    name, shard: None, ..
                } => name.clone(),
                Registration::Group {
                    name,
                    shard: Some(shard),
                    ..
                } => format!("{name}#{shard}"),
                Registration::Extra(name) => name.clone(),
            }
        }
    }

    /// One probed runtime, by runtime identity (several groups and
    /// `probe_runtime` names may share one runtime): at most one probe
    /// outstanding, one report series.
    #[cfg(all(feature = "async", not(spawned_sim)))]
    struct Target {
        runtime: Handle,
        /// Its names this pass, sorted.
        names: Vec<Registration>,
        outstanding: Option<(Arc<AtomicBool>, Watch<()>)>,
        /// A probe of an ended series (the runtime stopped being probed)
        /// that is still queued: the target is kept until it leaves the
        /// queue, and a new series adopts it instead of spawning another.
        retired: Option<Arc<AtomicBool>>,
        /// Who the current series is about, fixed at its first report
        /// (`group`, `system`), for its repeats and its `Ended`.
        who: Option<(String, Option<SystemId>)>,
    }

    /// Whether a probe's task still exists (queued or running): the task
    /// holds the only other clone of its flag, dropped when it completes or
    /// its runtime drops it at shutdown.
    #[cfg(all(feature = "async", not(spawned_sim)))]
    fn queued(ran: &Arc<AtomicBool>) -> bool {
        Arc::strong_count(ran) > 1
    }

    #[cfg(all(feature = "async", not(spawned_sim)))]
    impl Target {
        /// The names joined, and the system when every group name is of one
        /// system.
        fn describe(&self) -> (String, Option<SystemId>) {
            let group = self
                .names
                .iter()
                .map(Registration::display)
                .collect::<Vec<_>>()
                .join(", ");
            let mut systems = self.names.iter().filter_map(|name| match name {
                Registration::Group { system, .. } => Some(*system),
                Registration::Extra(_) => None,
            });
            let first = systems.next();
            let system = first.filter(|first| systems.all(|other| other == *first));
            (group, system)
        }

        /// The current series ends (the probe ran, or the runtime is no
        /// longer probed).
        fn end(&mut self, now: Instant, reports: &mut Vec<StallReport>) {
            if let Some((ran, mut watch)) = self.outstanding.take() {
                watch.last = now;
                if queued(&ran) {
                    self.retired = Some(ran);
                }
                if let Some((group, system)) = self.who.take() {
                    reports.push(starved(
                        &group,
                        system,
                        ReportAction::Ended,
                        watch.observed(),
                        0,
                    ));
                }
            }
        }
    }

    #[derive(Default)]
    pub(super) struct Probes {
        #[cfg(all(feature = "async", not(spawned_sim)))]
        targets: HashMap<RuntimeId, Target>,
        #[cfg(all(feature = "async", not(spawned_sim)))]
        extra: BTreeMap<String, Handle>,
        /// Each system's runtimes, kept for a pass that finds its state
        /// locked (sampling never waits on a system lock).
        #[cfg(all(feature = "async", not(spawned_sim)))]
        known: BTreeMap<SystemId, Vec<(String, Option<usize>, Handle)>>,
    }

    impl Probes {
        /// Probe `runtime` as `name`, replacing an earlier runtime of that
        /// name.
        #[cfg(all(feature = "async", not(spawned_sim)))]
        pub(super) fn add_extra(&mut self, name: String, runtime: Handle) {
            self.extra.insert(name, runtime);
        }

        /// Stop probing `name`; whether it was probed.
        #[cfg(all(feature = "async", not(spawned_sim)))]
        pub(super) fn remove_extra(&mut self, name: &str) -> bool {
            self.extra.remove(name).is_some()
        }

        /// Under the simulator nothing is probed (a probe task would change
        /// the schedule), nor without async runtimes.
        #[cfg(any(spawned_sim, not(feature = "async")))]
        pub(super) fn pass(&mut self, _: Duration, _: Instant, _: &mut Vec<StallReport>) {}

        #[cfg(all(feature = "async", not(spawned_sim)))]
        pub(super) fn pass(
            &mut self,
            limit: Duration,
            now: Instant,
            reports: &mut Vec<StallReport>,
        ) {
            let mut named: Vec<(Registration, Handle)> = self
                .extra
                .iter()
                .map(|(name, runtime)| (Registration::Extra(name.clone()), runtime.clone()))
                .collect();
            let mut known = BTreeMap::new();
            for system in super::super::table::systems::live() {
                let id = system.id();
                let runtimes = match system.try_async_runtimes() {
                    Some(runtimes) => runtimes,
                    None => self.known.remove(&id).unwrap_or_default(),
                };
                named.extend(runtimes.iter().map(|(name, shard, runtime)| {
                    let registration = Registration::Group {
                        system: id,
                        name: name.clone(),
                        shard: *shard,
                    };
                    (registration, runtime.clone())
                }));
                known.insert(id, runtimes);
            }
            self.known = known;
            named.sort_by(|a, b| a.0.cmp(&b.0));

            // Group the names by runtime.
            for target in self.targets.values_mut() {
                target.names.clear();
            }
            for (registration, runtime) in named {
                self.targets
                    .entry(runtime.id())
                    .or_insert_with(|| Target {
                        runtime,
                        names: Vec::new(),
                        outstanding: None,
                        retired: None,
                        who: None,
                    })
                    .names
                    .push(registration);
            }
            // In the order of each runtime's first name.
            let mut order: Vec<(Registration, RuntimeId)> = Vec::new();
            let mut gone = Vec::new();
            for (id, target) in &self.targets {
                match target.names.first() {
                    Some(first) => order.push((first.clone(), *id)),
                    None => gone.push(*id),
                }
            }
            order.sort_by(|a, b| a.0.cmp(&b.0));
            // A runtime no longer named ends its series; it is kept while
            // its probe is queued, so naming it again does not queue a
            // second one.
            let mut gone: Vec<RuntimeId> = gone;
            gone.sort_by(|a, b| self.targets[a].who.cmp(&self.targets[b].who));
            for id in gone {
                if let Some(target) = self.targets.get_mut(&id) {
                    target.end(now, reports);
                    if !target.retired.as_ref().is_some_and(queued) {
                        self.targets.remove(&id);
                    }
                }
            }
            for (_, id) in order {
                let Some(target) = self.targets.get_mut(&id) else {
                    continue;
                };
                match &mut target.outstanding {
                    Some((ran, _)) if ran.load(Ordering::Acquire) => target.end(now, reports),
                    Some((_, watch)) => {
                        if let Some(multiple) = watch.due(limit, now) {
                            let observed = watch.observed();
                            if target.who.is_none() {
                                target.who = Some(target.describe());
                            }
                            let (group, system) = target.who.clone().unwrap_or_default();
                            reports.push(starved(
                                &group,
                                system,
                                ReportAction::Reported,
                                observed,
                                multiple,
                            ));
                        }
                    }
                    None => {}
                }
                if target.outstanding.is_none() {
                    if let Some(ran) = target.retired.take().filter(queued) {
                        target.outstanding = Some((ran, Watch::new((), now)));
                        continue;
                    }
                    let ran = Arc::new(AtomicBool::new(false));
                    let flag = Arc::clone(&ran);
                    // A runtime shut down meanwhile never runs its probe; it
                    // leaves the list with its group (or `remove_probe`).
                    drop(target.runtime.spawn(async move {
                        flag.store(true, Ordering::Release);
                    }));
                    target.outstanding = Some((ran, Watch::new((), now)));
                }
            }
        }
    }

    #[cfg(all(feature = "async", not(spawned_sim)))]
    fn starved(
        group: &str,
        system: Option<SystemId>,
        action: ReportAction,
        observed: Duration,
        multiple: u32,
    ) -> StallReport {
        StallReport {
            detector: Detector::Starvation,
            action,
            actor_id: None,
            system,
            actor_type: None,
            label: None,
            kind: None,
            message: None,
            turn: None,
            observed,
            stamp_age: None,
            poll: None,
            group: Some(group.to_string()),
            mailbox_len: None,
            multiple,
        }
    }

    /// A stalled runtime that stops being probed and is probed again before
    /// it recovers keeps one probe queued, across repeated cycles.
    #[cfg(all(test, feature = "async", not(spawned_sim)))]
    mod tests {
        use super::*;

        #[test]
        fn renaming_a_stalled_runtime_keeps_one_probe_queued() {
            // Never driven: a probe spawned on it stays queued.
            let rt = spawned_rt::tasks::control_runtime().unwrap();
            let handle = rt.handle().clone();
            let id = handle.id();
            let tasks = || handle.metrics().num_alive_tasks();
            let limit = Duration::from_millis(10);
            let start = Instant::now();
            let mut probes = Probes::default();
            let mut reports = Vec::new();
            for cycle in 0..5u64 {
                let now = start + Duration::from_millis(100 * cycle);
                probes.add_extra("stalled".into(), handle.clone());
                probes.pass(limit, now, &mut reports);
                probes.pass(limit, now + limit, &mut reports);
                assert_eq!(tasks(), 1, "cycle {cycle}");
                assert!(probes.remove_extra("stalled"));
                probes.pass(limit, now + 2 * limit, &mut reports);
                let target = &probes.targets[&id];
                assert!(target.names.is_empty() && target.outstanding.is_none());
                assert_eq!(tasks(), 1, "cycle {cycle}");
            }
            let ours = |action| {
                reports
                    .iter()
                    .filter(|r| r.group.as_deref() == Some("stalled") && r.action == action)
                    .count()
            };
            assert_eq!(ours(ReportAction::Reported), 5);
            assert_eq!(ours(ReportAction::Ended), 5);
            // Once the probe leaves the queue the retired target is dropped.
            rt.block_on(spawned_rt::tasks::yield_now());
            assert_eq!(tasks(), 0);
            probes.pass(limit, start + Duration::from_secs(1), &mut reports);
            assert!(!probes.targets.contains_key(&id));
        }
    }
}

// ---------------------------------------------------------------------------
// Threads (not under the simulator)
// ---------------------------------------------------------------------------

#[cfg(not(spawned_sim))]
mod threads {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    /// A started watchdog is running in this process.
    static RUNNING: AtomicBool = AtomicBool::new(false);
    /// The last delivery thread: alive, and since when it has been inside
    /// one delivery (`None` when waiting for a report).
    static DELIVERY: Mutex<Option<Arc<DeliveryState>>> = Mutex::new(None);

    struct DeliveryState {
        alive: AtomicBool,
        busy_since: Mutex<Option<std::time::Instant>>,
    }

    pub(super) struct Threads {
        stop: Option<mpsc::Sender<()>>,
        sampler: Option<std::thread::JoinHandle<()>>,
        reports: mpsc::SyncSender<StallReport>,
    }

    impl Threads {
        pub(super) fn start(
            config: WatchdogConfig,
            shared: Arc<Shared>,
        ) -> Result<Self, WatchdogError> {
            if RUNNING.swap(true, Ordering::AcqRel) {
                return Err(WatchdogError::AlreadyRunning);
            }
            let started = Self::spawn(config, shared);
            if started.is_err() {
                RUNNING.store(false, Ordering::Release);
            }
            started
        }

        fn spawn(config: WatchdogConfig, shared: Arc<Shared>) -> Result<Self, WatchdogError> {
            // A previous delivery thread still inside a delivery: refuse,
            // after a short grace for one that is just finishing.
            let previous = lock(&DELIVERY).clone();
            if let Some(previous) = previous {
                let grace = std::time::Instant::now() + Duration::from_millis(200);
                while previous.alive.load(Ordering::Acquire) && std::time::Instant::now() < grace {
                    std::thread::sleep(Duration::from_millis(5));
                }
                if previous.alive.load(Ordering::Acquire) {
                    let since = *lock(&previous.busy_since);
                    return Err(WatchdogError::DeliveryStuck {
                        blocked_for: since.map_or(Duration::ZERO, |s| s.elapsed()),
                    });
                }
            }
            let (reports, rx) = mpsc::sync_channel::<StallReport>(config.report_capacity.max(1));
            let state = Arc::new(DeliveryState {
                alive: AtomicBool::new(true),
                busy_since: Mutex::new(None),
            });
            let delivery_state = Arc::clone(&state);
            let dump_dir = config.dump_dir.clone();
            std::thread::Builder::new()
                .name("spawned-watchdog-delivery".into())
                .spawn(move || deliver_loop(rx, delivery_state, dump_dir))
                .map_err(|e| WatchdogError::Spawn(e.to_string()))?;
            *lock(&DELIVERY) = Some(state);

            let (stop, stopped) = mpsc::channel::<()>();
            let every = config.sample_every.max(Duration::from_millis(1));
            let sender = reports.clone();
            let sampler = std::thread::Builder::new()
                .name("spawned-watchdog".into())
                .spawn(move || {
                    // A message or a dropped sender is the stop.
                    while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(every) {
                        let (found, kills) = run_pass(&shared, None);
                        notify_all(kills);
                        send_all(&shared, &sender, found);
                    }
                })
                .map_err(|e| WatchdogError::Spawn(e.to_string()))?;
            Ok(Self {
                stop: Some(stop),
                sampler: Some(sampler),
                reports,
            })
        }

        /// Hand `check_now`'s reports to the delivery thread too.
        pub(super) fn deliver(&self, shared: &Shared, reports: &[StallReport]) {
            send_all(shared, &self.reports, reports.to_vec());
        }
    }

    fn send_all(
        shared: &Shared,
        sender: &mpsc::SyncSender<StallReport>,
        reports: Vec<StallReport>,
    ) {
        for report in reports {
            if sender.try_send(report).is_err() {
                lock(&shared.stats).reports_dropped += 1;
                #[cfg(feature = "metrics")]
                crate::metrics::watchdog(0, true);
            }
        }
    }

    impl Drop for Threads {
        /// Join only the sampling thread (it runs no user code and ends within
        /// one sample); the delivery thread is detached and ends when its
        /// current delivery returns.
        fn drop(&mut self) {
            drop(self.stop.take());
            if let Some(sampler) = self.sampler.take() {
                let _ = sampler.join();
            }
            RUNNING.store(false, Ordering::Release);
        }
    }

    fn deliver_loop(
        rx: mpsc::Receiver<StallReport>,
        state: Arc<DeliveryState>,
        dump_dir: Option<std::path::PathBuf>,
    ) {
        let mut last_dump: Option<std::time::Instant> = None;
        for report in rx {
            *lock(&state.busy_since) = Some(std::time::Instant::now());
            emit(&report);
            if report.action == ReportAction::Reported {
                if let Some(dir) = &dump_dir {
                    if last_dump.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                        last_dump = Some(std::time::Instant::now());
                        dump(dir);
                    }
                }
            }
            *lock(&state.busy_since) = None;
        }
        state.alive.store(false, Ordering::Release);
    }

    const DUMP_PREFIX: &str = "spawned-stall-";
    const DUMPS_KEPT: usize = 16;

    /// Write the process snapshot, then keep the newest files.
    fn dump(dir: &std::path::Path) {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let path = dir.join(format!("{DUMP_PREFIX}{millis:016}.json"));
        let json = super::super::snapshot().to_json();
        if let Err(error) = std::fs::write(&path, json) {
            crate::actor_cleanup::log_safely(|| {
                tracing::warn!(target: "spawned::stall", path = %path.display(), %error,
                    "stall dump could not be written");
            });
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut dumps: Vec<std::path::PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(DUMP_PREFIX) && n.ends_with(".json"))
            })
            .collect();
        dumps.sort();
        let excess = dumps.len().saturating_sub(DUMPS_KEPT);
        for old in &dumps[..excess] {
            let _ = std::fs::remove_file(old);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Limit;
    use super::*;

    #[test]
    fn a_watch_reports_at_one_two_and_four_times_then_stops() {
        let start = Instant::now();
        let mut watch = Watch::new(7u64, start);
        let limit = Duration::from_millis(10);
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(watch.due(limit, at(9)), None);
        assert_eq!(watch.due(limit, at(10)), Some(1));
        assert_eq!(watch.due(limit, at(15)), None);
        assert_eq!(watch.due(limit, at(20)), Some(2));
        assert_eq!(watch.due(limit, at(40)), Some(4));
        assert_eq!(watch.due(limit, at(1000)), None);
        assert_eq!(watch.observed(), Duration::from_millis(1000));
    }

    #[test]
    fn a_long_mailbox_reports_at_one_two_and_four_times_enable() {
        let mut watch = Watch::new((), Instant::now());
        assert_eq!(mailbox_due(&mut watch, 10, 9), None);
        assert_eq!(mailbox_due(&mut watch, 10, 10), Some(1));
        assert_eq!(mailbox_due(&mut watch, 10, 19), None);
        assert_eq!(mailbox_due(&mut watch, 10, 20), Some(2));
        assert_eq!(mailbox_due(&mut watch, 10, 15), None);
        assert_eq!(mailbox_due(&mut watch, 10, 40), Some(4));
        assert_eq!(mailbox_due(&mut watch, 10, 1_000), None);
        // A jump reports the highest multiple reached, once.
        let mut watch = Watch::new((), Instant::now());
        assert_eq!(mailbox_due(&mut watch, 10, 45), Some(4));
        assert_eq!(mailbox_due(&mut watch, 10, 45), None);
        // A multiple past `u64::MAX` is never reached.
        let mut watch = Watch::new((), Instant::now());
        assert_eq!(mailbox_due(&mut watch, u64::MAX, u64::MAX), Some(1));
        assert_eq!(mailbox_due(&mut watch, u64::MAX, u64::MAX), None);
    }

    #[test]
    fn a_limit_inherits_is_off_or_set() {
        let d = Some(Duration::from_secs(1));
        assert_eq!(Limit::Inherit.resolve(d), d);
        assert_eq!(Limit::<Duration>::Off.resolve(d), None);
        assert_eq!(
            Limit::At(Duration::from_secs(3)).resolve(d),
            Some(Duration::from_secs(3))
        );
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn invalid_limits_are_normalized() {
        let config = normalized(
            WatchdogConfig::new()
                .long_turn(Some(Duration::ZERO))
                .long_poll(Some(Duration::ZERO))
                .long_mailbox(Some((5, 50))),
        );
        assert_eq!(config.long_turn, Some(Duration::from_millis(1)));
        assert_eq!(config.long_poll, Some(Duration::from_millis(1)));
        assert_eq!(config.long_mailbox, Some((5, 4)));
        assert_eq!(
            normalized(WatchdogConfig::new().long_mailbox(Some((0, 0)))).long_mailbox,
            Some((1, 0))
        );
    }
}
