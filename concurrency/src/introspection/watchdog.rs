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
//!   after `starvation`. Reported before it runs; one probe per runtime at a
//!   time.
//! - **D4 long mailbox**: `len >= enable`, cleared at `len <= disable`.
//!
//! Policy: report only (the fenced kill is a later step). Each stall is
//! reported at its threshold, again at 2x and 4x, and once more (`Ended`)
//! when it is over. Reads are out of band (I1): activity words and mailbox
//! counters, in `ActorId` order, with no waker, no user code and no
//! scheduling decision, so a simulated run's tape is the same with or
//! without [`Watchdog::check_now`].
//!
//! [`Watchdog::start`] runs a sampling thread and a delivery thread (OS
//! threads, so they work when every runtime worker is blocked). Sampling
//! pushes reports into a bounded channel; delivery emits the
//! `spawned::stall` events, counts metrics and writes dumps. A blocked
//! delivery (a stuck `tracing` subscriber, a full disk) never stops
//! sampling: reports past the channel are dropped and counted.

use super::activity::{clock, Read};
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
/// `WatchdogConfig::new()` and the setters.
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
    /// mailbox drained, the probe ran, or the actor is gone.
    Ended,
}

impl ReportAction {
    pub fn as_str(self) -> &'static str {
        match self {
            ReportAction::Reported => "reported",
            ReportAction::Ended => "ended",
        }
    }
}

/// One watchdog finding. Actor fields are `None` for starvation, which names
/// a runtime in `group`.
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
    /// The actor's execution group, or the probed runtime's name (D3).
    pub group: Option<String>,
    pub mailbox_len: Option<u64>,
    /// The threshold this report passed (1, 2 or 4 times the limit); 0 for
    /// `Ended`.
    pub multiple: u32,
}

/// Why [`Watchdog::start`] refused.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WatchdogError {
    /// Another started watchdog is running in this process.
    AlreadyRunning,
    /// A previous watchdog's delivery thread is still blocked (in a
    /// `tracing` subscriber or a dump write) after the given time; no new
    /// thread is started, so blocked threads cannot accumulate.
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

    /// Probe `runtime` for starvation (D3) under `name`, besides the async
    /// groups of every live `ActorSystem`, which are probed automatically.
    #[cfg(all(feature = "async", not(spawned_sim)))]
    pub fn probe_runtime(&self, runtime: spawned_rt::tasks::Handle, name: &str) {
        lock(&self.shared.sampler)
            .probes
            .add_extra(name.to_string(), runtime);
    }

    /// One sampling pass over every actor and runtime, now; returns its
    /// reports. A started watchdog also delivers them.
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
        let reports = run_pass(&self.shared, only);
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

fn run_pass(shared: &Shared, only: Option<SystemId>) -> Vec<StallReport> {
    let reports = lock(&shared.sampler).pass(Instant::now(), only);
    let mut stats = lock(&shared.stats);
    stats.passes += 1;
    stats.reports += reports.len() as u64;
    drop(stats);
    #[cfg(feature = "metrics")]
    for report in &reports {
        if report.action == ReportAction::Reported {
            crate::metrics::watchdog(detector_index(report.detector), false);
        }
    }
    reports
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

#[derive(Default)]
struct Seen {
    /// The open activity's turn id.
    turn: Option<Watch<u64>>,
    /// The running poll: `(turn, poll word)`.
    poll: Option<Watch<(u64, u64)>>,
    /// The mailbox is over its limit since this sighting.
    mailbox: Option<Watch<()>>,
}

struct Sampler {
    config: WatchdogConfig,
    actors: BTreeMap<ActorId, Seen>,
    probes: probes::Probes,
}

/// What a report says about its actor, read once per report.
struct Context<'a> {
    handle: &'a ChildHandle,
    read: &'a Read,
    polled: bool,
}

impl Sampler {
    fn new(config: WatchdogConfig) -> Self {
        Self {
            config,
            actors: BTreeMap::new(),
            probes: probes::Probes::default(),
        }
    }

    fn pass(&mut self, now: Instant, only: Option<SystemId>) -> Vec<StallReport> {
        let mut reports = Vec::new();
        let handles = super::table::all();
        let mut listed = Vec::with_capacity(handles.len());
        for handle in &handles {
            let meta = &handle.signal_target().meta;
            if let Some(system) = only {
                if system_of(handle) != Some(system) {
                    continue;
                }
            }
            listed.push(handle.id());
            // A contended read keeps the previous observation.
            let Some(read) = meta.activity().read() else {
                continue;
            };
            let seen = self.actors.entry(handle.id()).or_default();
            let polled = polls_on_shared_worker(handle);
            let cx = Context {
                handle,
                read: &read,
                polled: meta.host != Host::Native,
            };
            sample_actor(
                &self.config,
                meta.stall(),
                seen,
                &cx,
                polled,
                now,
                &mut reports,
            );
        }
        // Actors gone since the last pass (published, or outside `only`'s
        // system now: never, ids are not reused) end their stalls.
        let gone: Vec<ActorId> = self
            .actors
            .keys()
            .filter(|id| listed.binary_search(id).is_err())
            .copied()
            .collect();
        for id in gone {
            let seen = self.actors.remove(&id).unwrap_or_default();
            if only.is_some() {
                // Another system's actor: not this pass's to end.
                self.actors.insert(id, seen);
                continue;
            }
            end_all(id, seen, &mut reports);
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
    polled: bool,
    now: Instant,
    reports: &mut Vec<StallReport>,
) {
    let read = cx.read;
    let id = cx.handle.id();
    let message_kind = matches!(
        read.kind(),
        super::activity::Kind::MessageTurn | super::activity::Kind::ExitReceived
    );

    // D2: the same open activity.
    let open = read.is_open().then(|| read.turn());
    match (seen.turn, open) {
        (Some(watch), Some(turn)) if watch.key == turn => {}
        (previous, _) => {
            if let Some(watch) = previous.filter(|w| w.reported > 0) {
                reports.push(ended(
                    Detector::LongTurn,
                    id,
                    watch.observed(),
                    Some(watch.key),
                ));
            }
            seen.turn = open.map(|turn| Watch::new(turn, now));
        }
    }
    if let (Some(watch), Some(limit)) = (seen.turn.as_mut(), limits.long_turn.or(config.long_turn))
    {
        if let Some(multiple) = watch.due(limit, now) {
            let observed = watch.observed();
            reports.push(report(
                Detector::LongTurn,
                cx,
                message_kind,
                observed,
                multiple,
            ));
        }
    }

    // D1: the same poll, still running.
    let poll = if polled {
        read.open_poll().map(|word| (read.turn(), word))
    } else {
        None
    };
    match (seen.poll, poll) {
        (Some(watch), Some(key)) if watch.key == key => {}
        (previous, _) => {
            if let Some(watch) = previous.filter(|w| w.reported > 0) {
                reports.push(ended(
                    Detector::LongPoll,
                    id,
                    watch.observed(),
                    Some(watch.key.0),
                ));
            }
            seen.poll = poll.map(|key| Watch::new(key, now));
        }
    }
    if let (Some(watch), Some(limit)) = (seen.poll.as_mut(), limits.long_poll.or(config.long_poll))
    {
        if let Some(multiple) = watch.due(limit, now) {
            let observed = watch.observed();
            reports.push(report(
                Detector::LongPoll,
                cx,
                message_kind,
                observed,
                multiple,
            ));
        }
    }

    // D4: hysteresis between enable and disable.
    match limits.long_mailbox.or(config.long_mailbox) {
        Some((enable, disable)) => {
            let len = cx.handle.signal_target().meta.activity().mailbox().len;
            match seen.mailbox.as_mut() {
                None if len >= enable => {
                    let mut watch = Watch::new((), now);
                    watch.reported = 1;
                    seen.mailbox = Some(watch);
                    reports.push(report(
                        Detector::LongMailbox,
                        cx,
                        message_kind,
                        Duration::ZERO,
                        1,
                    ));
                }
                Some(watch) if len <= disable => {
                    watch.last = now;
                    let mut end = ended(Detector::LongMailbox, id, watch.observed(), None);
                    end.mailbox_len = Some(len);
                    reports.push(end);
                    seen.mailbox = None;
                }
                Some(watch) => watch.last = now,
                None => {}
            }
        }
        None => {
            if let Some(watch) = seen.mailbox.take() {
                reports.push(ended(Detector::LongMailbox, id, watch.observed(), None));
            }
        }
    }
}

/// Every reported stall of an actor that is gone ends.
fn end_all(id: ActorId, seen: Seen, reports: &mut Vec<StallReport>) {
    if let Some(watch) = seen.turn.filter(|w| w.reported > 0) {
        reports.push(ended(
            Detector::LongTurn,
            id,
            watch.observed(),
            Some(watch.key),
        ));
    }
    if let Some(watch) = seen.poll.filter(|w| w.reported > 0) {
        reports.push(ended(
            Detector::LongPoll,
            id,
            watch.observed(),
            Some(watch.key.0),
        ));
    }
    if let Some(watch) = seen.mailbox {
        reports.push(ended(Detector::LongMailbox, id, watch.observed(), None));
    }
}

fn report(
    detector: Detector,
    cx: &Context<'_>,
    message_kind: bool,
    observed: Duration,
    multiple: u32,
) -> StallReport {
    let meta = &cx.handle.signal_target().meta;
    let activity = cx.read.activity(cx.polled);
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
        mailbox_len: Some(meta.activity().mailbox().len),
        multiple,
    }
}

fn ended(detector: Detector, id: ActorId, observed: Duration, turn: Option<u64>) -> StallReport {
    StallReport {
        detector,
        action: ReportAction::Ended,
        actor_id: Some(id),
        system: None,
        actor_type: None,
        label: None,
        kind: None,
        message: None,
        turn: turn.map(TurnId),
        observed,
        stamp_age: None,
        poll: None,
        group: None,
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
    use std::sync::atomic::{AtomicBool, Ordering};

    /// One probed runtime: at most one probe outstanding.
    #[cfg(all(feature = "async", not(spawned_sim)))]
    struct Target {
        runtime: spawned_rt::tasks::Handle,
        outstanding: Option<(Arc<AtomicBool>, Watch<()>)>,
        /// Still named by a live system or `probe_runtime` in the last pass.
        live: bool,
    }

    #[derive(Default)]
    pub(super) struct Probes {
        #[cfg(all(feature = "async", not(spawned_sim)))]
        targets: BTreeMap<String, Target>,
        #[cfg(all(feature = "async", not(spawned_sim)))]
        extra: Vec<(String, spawned_rt::tasks::Handle)>,
    }

    impl Probes {
        #[cfg(all(feature = "async", not(spawned_sim)))]
        pub(super) fn add_extra(&mut self, name: String, runtime: spawned_rt::tasks::Handle) {
            self.extra.retain(|(n, _)| *n != name);
            self.extra.push((name, runtime));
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
            let mut named: Vec<(String, spawned_rt::tasks::Handle)> = self.extra.clone();
            for system in super::super::table::systems::live() {
                named.extend(system.async_runtimes());
            }
            for target in self.targets.values_mut() {
                target.live = false;
            }
            for (name, runtime) in named {
                self.targets
                    .entry(name)
                    .and_modify(|t| t.live = true)
                    .or_insert(Target {
                        runtime,
                        outstanding: None,
                        live: true,
                    });
            }
            self.targets.retain(|_, t| t.live);
            for (name, target) in &mut self.targets {
                match &mut target.outstanding {
                    Some((ran, watch)) if ran.load(Ordering::Acquire) => {
                        watch.last = now;
                        if watch.reported > 0 {
                            reports.push(starved(name, ReportAction::Ended, watch.observed(), 0));
                        }
                        target.outstanding = None;
                    }
                    Some((_, watch)) => {
                        if let Some(multiple) = watch.due(limit, now) {
                            reports.push(starved(
                                name,
                                ReportAction::Reported,
                                watch.observed(),
                                multiple,
                            ));
                        }
                    }
                    None => {}
                }
                if target.outstanding.is_none() {
                    let ran = Arc::new(AtomicBool::new(false));
                    let flag = Arc::clone(&ran);
                    // A probe of a runtime shut down meanwhile never runs; the
                    // runtime leaves the list with its system.
                    drop(target.runtime.spawn(async move {
                        flag.store(true, Ordering::Release);
                    }));
                    target.outstanding = Some((ran, Watch::new((), now)));
                }
            }
        }
    }

    #[cfg(all(feature = "async", not(spawned_sim)))]
    fn starved(name: &str, action: ReportAction, observed: Duration, multiple: u32) -> StallReport {
        StallReport {
            detector: Detector::Starvation,
            action,
            actor_id: None,
            system: None,
            actor_type: None,
            label: None,
            kind: None,
            message: None,
            turn: None,
            observed,
            stamp_age: None,
            poll: None,
            group: Some(name.to_string()),
            mailbox_len: None,
            multiple,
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
                        let found = run_pass(&shared, None);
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
    fn a_limit_inherits_is_off_or_set() {
        let d = Some(Duration::from_secs(1));
        assert_eq!(Limit::Inherit.or(d), d);
        assert_eq!(Limit::<Duration>::Off.or(d), None);
        assert_eq!(
            Limit::At(Duration::from_secs(3)).or(d),
            Some(Duration::from_secs(3))
        );
    }
}
