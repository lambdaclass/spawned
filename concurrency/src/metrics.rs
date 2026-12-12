//! Optional, bounded framework metrics (`metrics` Cargo feature).
//!
//! Counters cover all operations; histograms contain sampled elapsed times.
//! There are no actor/message labels, callbacks, background tasks or network I/O.
//! See `docs/GUIDE.md` (Metrics section) for accounting and raw-receiver limitations.
//!
//! ```
//! use spawned_concurrency::metrics::{self, Config};
//! metrics::configure(Config::new().timing_sample_every(16)).unwrap();
//! let snapshot = metrics::snapshot();
//! assert_eq!(snapshot.actors_active, 0);
//! let text = metrics::render_prometheus();
//! assert!(text.contains("spawned_mailbox_depth"));
//! ```
use crate::{ActorError, ExitReason};
use std::{
    fmt::Write,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex, OnceLock,
    },
};
// Virtual time under `--cfg spawned_sim`; `std::time::Instant` otherwise.
use spawned_rt::time::Instant;

/// Timing samples are deterministic, one in every N observations per category.
/// Zero disables clocks/histograms while retaining counters and gauges.
/// Non-exhaustive: `Config::new().timing_sample_every(n)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Config {
    pub timing_sample_every: u64,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            timing_sample_every: 1,
        }
    }
}
impl Config {
    /// Time every observation (`timing_sample_every = 1`).
    pub fn new() -> Self {
        Self::default()
    }
    /// Time one in every `n` observations per category; 0 keeps counters
    /// and gauges only.
    pub fn timing_sample_every(mut self, n: u64) -> Self {
        self.timing_sample_every = n;
        self
    }
}
struct SamplingPolicy {
    // Only explicit requirements compose. Implicit default instrumentation must
    // not prevent an embedded component from configuring sampling later.
    requested: Mutex<Option<u64>>,
    interval: AtomicU64,
}
impl SamplingPolicy {
    fn new(requested: Option<u64>) -> Self {
        Self {
            interval: AtomicU64::new(requested.unwrap_or(1)),
            requested: Mutex::new(requested),
        }
    }
}
static CONFIG: OnceLock<SamplingPolicy> = OnceLock::new();
/// Set timing policy before creating actors, messages or observed requests.
/// Returns the supplied configuration if instrumentation has already initialized.
pub fn configure(config: Config) -> Result<(), Config> {
    CONFIG
        .set(SamplingPolicy::new(Some(config.timing_sample_every)))
        .map_err(|_| config)
}
/// Merge a component's process-lifetime timing requirement, even after actors start.
///
/// The most frequent requested sampling wins: the smallest nonzero interval.
/// Zero requests counters only and never disables another component's timings.
/// Requirements cannot be withdrawn; counters and histograms remain process-wide.
/// This opt-in alternative to [`configure`] lets embedded libraries compose
/// without racing to initialize a single immutable policy.
pub fn configure_composable(config: Config) {
    let policy = CONFIG.get_or_init(|| SamplingPolicy::new(None));
    let mut requested = policy.requested.lock().unwrap_or_else(|p| p.into_inner());
    let interval = requested.map_or(config.timing_sample_every, |current| {
        merge_sampling(current, config.timing_sample_every)
    });
    *requested = Some(interval);
    policy.interval.store(interval, Relaxed);
}

/// The current effective policy. Reading this initializes the default policy
/// (sample every observation) if no component has configured instrumentation.
pub fn configuration() -> Config {
    Config {
        timing_sample_every: CONFIG
            .get_or_init(|| SamplingPolicy::new(None))
            .interval
            .load(Relaxed),
    }
}

fn merge_sampling(current: u64, requested: u64) -> u64 {
    match (current, requested) {
        (0, value) | (value, 0) => value,
        _ => current.min(requested),
    }
}

fn sample(sequence: &AtomicU64) -> Option<Instant> {
    let every = configuration().timing_sample_every;
    (every != 0 && sequence.fetch_add(1, Relaxed).is_multiple_of(every)).then(Instant::now)
}

/// Non-cumulative bucket upper limits in nanoseconds. The last bucket is +Inf.
pub const BUCKET_BOUNDS_NS: [u64; 32] = {
    let mut bounds = [u64::MAX; 32];
    let mut i = 0;
    while i < 31 {
        bounds[i] = 1_000u64 << i;
        i += 1;
    }
    bounds
};
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HistogramSnapshot {
    pub buckets: [u64; 32],
    pub count: u64,
    pub sum_ns: u64,
    pub max_ns: u64,
}
struct Histogram {
    buckets: [AtomicU64; 32],
    count: AtomicU64,
    sum: AtomicU64,
    max: AtomicU64,
}
impl Histogram {
    const fn new() -> Self {
        Self {
            buckets: [const { AtomicU64::new(0) }; 32],
            count: AtomicU64::new(0),
            sum: AtomicU64::new(0),
            max: AtomicU64::new(0),
        }
    }
    fn record(&self, elapsed: std::time::Duration) {
        let ns = elapsed.as_nanos().min(u64::MAX as u128) as u64;
        let bucket = BUCKET_BOUNDS_NS
            .iter()
            .position(|&bound| ns <= bound)
            .unwrap_or(31);
        self.buckets[bucket].fetch_add(1, Relaxed);
        self.sum
            .fetch_update(Relaxed, Relaxed, |sum| Some(sum.saturating_add(ns)))
            .unwrap();
        self.max.fetch_max(ns, Relaxed);
        self.count.fetch_add(1, Relaxed);
    }
    fn snapshot(&self) -> HistogramSnapshot {
        HistogramSnapshot {
            buckets: std::array::from_fn(|i| self.buckets[i].load(Relaxed)),
            count: self.count.load(Relaxed),
            sum_ns: self.sum.load(Relaxed),
            max_ns: self.max.load(Relaxed),
        }
    }
}
macro_rules! counters {
    ($($name:ident),* $(,)?) => {
        struct Counters { $( $name: AtomicU64, )* }
        static COUNTERS: Counters = Counters { $( $name: AtomicU64::new(0), )* };
        /// Process aggregates. Reads are independent atomic samples, not a
        /// transaction. Conservation equations hold after operations quiesce.
        #[derive(Debug, Clone)]
        #[non_exhaustive]
        pub struct Snapshot { $( pub $name: u64, )* pub queue_wait: HistogramSnapshot, pub handler_duration: HistogramSnapshot, pub request_latency: HistogramSnapshot, pub deferred_reply_latency: HistogramSnapshot }
        fn read_snapshot() -> Snapshot { Snapshot { $( $name: COUNTERS.$name.load(Relaxed), )* queue_wait: QUEUE_WAIT.snapshot(), handler_duration: HANDLER_DURATION.snapshot(), request_latency: REQUEST_LATENCY.snapshot(), deferred_reply_latency: DEFERRED_REPLY_LATENCY.snapshot() } }
        fn render_counters(out: &mut String, s: &Snapshot) {
            $(
                let name = concat!("spawned_", stringify!($name));
                let kind = if name.ends_with("_total") { "counter" } else { "gauge" };
                writeln!(out, "# TYPE {name} {kind}\n{name} {}", s.$name).unwrap();
            )*
        }
    };
}
counters!(
    actors_spawned_total,
    actors_active,
    actors_exited_normal_total,
    actors_exited_shutdown_total,
    actors_exited_panic_total,
    actors_exited_kill_total,
    actors_exited_killed_total,
    actors_exited_noproc_total,
    messages_enqueued_total,
    messages_rejected_total,
    mailbox_depth,
    messages_handled_total,
    messages_discarded_total,
    handlers_active,
    handlers_completed_total,
    handlers_panicked_total,
    handlers_aborted_total,
    replies_sent_total,
    reply_receivers_dropped_total,
    requests_started_total,
    requests_active,
    requests_replied_total,
    requests_timed_out_total,
    requests_actor_stopped_total,
    requests_noproc_total,
    requests_reply_dropped_total,
    requests_overloaded_total,
    requests_cancelled_total,
    deferred_tokens_total,
    deferred_pending,
    deferred_replied_total,
    deferred_expired_total,
    deferred_dropped_total,
    deferred_stopped_total,
    deferred_abandoned_total,
    deferred_overloaded_total,
    jobs_started_total,
    jobs_running,
    jobs_completed_total,
    jobs_panicked_total,
    jobs_deadline_exceeded_total,
    jobs_cancelled_total,
    jobs_fenced_total,
    jobs_rejected_total,
    jobs_emits_total,
    jobs_unfinished_at_stop_total,
    // Retained internal structures (`live`): each returns to its idle
    // baseline once the work that created it is gone.
    reply_slots_alive,
    reply_tokens_alive,
    reply_registries_alive,
    pending_replies_entries,
    deadline_heap_entries,
    deadline_service_entries,
    deadline_service_actors,
    jobs_alive,
    monitors_alive,
    link_records_alive,
    registered_names,
    timers_alive,
    disposal_queue_entries,
    disposal_workers_alive,
    disposal_workers_idle,
    disposal_workers_capped_total,
    // The stall watchdog (`introspection` feature): reports by detector
    // (each first report of a stall and its 2x and 4x repeats), and reports
    // dropped because delivery was behind.
    watchdog_long_polls_total,
    watchdog_long_turns_total,
    watchdog_long_mailboxes_total,
    watchdog_starvations_total,
    watchdog_reports_dropped_total,
    // The fenced kill (`kill_after`): kills committed, and kills due whose
    // CAS failed (the activity had ended).
    watchdog_kills_total,
    watchdog_kills_skipped_total,
);

/// A watchdog report (`detector`: 0 long poll, 1 long turn, 2 long mailbox,
/// 3 starvation) or, with `dropped`, one dropped before delivery.
#[cfg(feature = "introspection")]
pub(crate) fn watchdog(detector: u8, dropped: bool) {
    let counter = if dropped {
        &COUNTERS.watchdog_reports_dropped_total
    } else {
        match detector {
            0 => &COUNTERS.watchdog_long_polls_total,
            1 => &COUNTERS.watchdog_long_turns_total,
            2 => &COUNTERS.watchdog_long_mailboxes_total,
            _ => &COUNTERS.watchdog_starvations_total,
        }
    };
    counter.fetch_add(1, Relaxed);
}

/// A fenced kill of the watchdog: committed, or skipped (its CAS failed).
#[cfg(feature = "introspection")]
pub(crate) fn watchdog_kill(committed: bool) {
    if committed {
        &COUNTERS.watchdog_kills_total
    } else {
        &COUNTERS.watchdog_kills_skipped_total
    }
    .fetch_add(1, Relaxed);
}

/// Process aggregates (see [`Snapshot`]). The deadline service's and the
/// disposal pool's sizes are read here, each under its own lock; every other
/// value is an atomic load.
pub fn snapshot() -> Snapshot {
    let (entries, actors) = crate::reply::deadline::service_sizes();
    COUNTERS
        .deadline_service_entries
        .store(entries as u64, Relaxed);
    COUNTERS
        .deadline_service_actors
        .store(actors as u64, Relaxed);
    let (queued, workers, idle) = crate::reply::disposal::pool_sizes();
    COUNTERS
        .disposal_queue_entries
        .store(queued as u64, Relaxed);
    COUNTERS
        .disposal_workers_alive
        .store(workers as u64, Relaxed);
    COUNTERS.disposal_workers_idle.store(idle as u64, Relaxed);
    read_snapshot()
}
static QUEUE_WAIT: Histogram = Histogram::new();
static HANDLER_DURATION: Histogram = Histogram::new();
static REQUEST_LATENCY: Histogram = Histogram::new();
static DEFERRED_REPLY_LATENCY: Histogram = Histogram::new();
static DEFERRED_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static MESSAGE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static REQUEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Render a fixed set of Prometheus text-format counters, gauges and histograms.
/// Call from the application's exporter/HTTP task; no server is started here.
pub fn render_prometheus() -> String {
    let snapshot = snapshot();
    let mut out = String::with_capacity(16_384);
    render_counters(&mut out, &snapshot);
    for (name, hist) in [
        ("spawned_queue_wait_seconds", &snapshot.queue_wait),
        (
            "spawned_handler_duration_seconds",
            &snapshot.handler_duration,
        ),
        ("spawned_request_latency_seconds", &snapshot.request_latency),
        (
            "spawned_deferred_reply_latency_seconds",
            &snapshot.deferred_reply_latency,
        ),
    ] {
        writeln!(out, "# TYPE {name} histogram").unwrap();
        let mut count = 0;
        for (&bound, &bucket) in BUCKET_BOUNDS_NS.iter().zip(&hist.buckets) {
            count += bucket;
            if bound == u64::MAX {
                writeln!(out, "{name}_bucket{{le=\"+Inf\"}} {count}").unwrap();
            } else {
                writeln!(
                    out,
                    "{name}_bucket{{le=\"{}\"}} {count}",
                    bound as f64 / 1e9
                )
                .unwrap();
            }
        }
        // Derive count from this snapshot's buckets so +Inf always equals count,
        // even if an observation arrived between independent atomic loads.
        writeln!(
            out,
            "{name}_count {count}\n{name}_sum {}\n# TYPE {name}_max gauge\n{name}_max {}",
            hist.sum_ns as f64 / 1e9,
            hist.max_ns as f64 / 1e9
        )
        .unwrap();
    }
    out
}

/// Deferred-reply and pipe-to-self job accounting
/// (docs/design/deferred-replies.md; `spawned_deferred_*`, `spawned_jobs_*`).
pub(crate) mod hooks {
    use super::{sample, Instant, COUNTERS, DEFERRED_REPLY_LATENCY, DEFERRED_SEQUENCE};
    use std::sync::atomic::Ordering::Relaxed;

    /// When a token was deferred, for a sampled reply latency.
    pub(crate) type DeferStamp = Option<Instant>;

    /// `defer()` took a credit: the slot now has a live token.
    pub(crate) fn deferred() -> DeferStamp {
        COUNTERS.deferred_tokens_total.fetch_add(1, Relaxed);
        COUNTERS.deferred_pending.fetch_add(1, Relaxed);
        sample(&DEFERRED_SEQUENCE)
    }

    /// A deferred token delivered its reply.
    pub(crate) fn deferred_replied(at: &DeferStamp) {
        if let Some(at) = at {
            DEFERRED_REPLY_LATENCY.record(at.elapsed());
        }
    }

    /// A slot left `OPEN` for `kind` (the model's terminal name); `token`
    /// tells whether a deferred token was live.
    pub(crate) fn left_open(kind: &'static str, token: bool) {
        if kind == "overloaded" {
            COUNTERS.deferred_overloaded_total.fetch_add(1, Relaxed);
        }
        if !token {
            return;
        }
        COUNTERS.deferred_pending.fetch_sub(1, Relaxed);
        match kind {
            "ok" => &COUNTERS.deferred_replied_total,
            "timeout" => &COUNTERS.deferred_expired_total,
            "dropped" => &COUNTERS.deferred_dropped_total,
            "stopped" => &COUNTERS.deferred_stopped_total,
            "abandoned" => &COUNTERS.deferred_abandoned_total,
            _ => return,
        }
        .fetch_add(1, Relaxed);
    }

    pub(crate) fn job_started() {
        COUNTERS.jobs_started_total.fetch_add(1, Relaxed);
        COUNTERS.jobs_running.fetch_add(1, Relaxed);
    }
    pub(crate) fn job_ended() {
        COUNTERS.jobs_running.fetch_sub(1, Relaxed);
    }
    /// The terminal notification was taken: `ok`, `panicked` or `deadline`.
    pub(crate) fn job_notified(end: &'static str) {
        match end {
            "ok" => &COUNTERS.jobs_completed_total,
            "panicked" => &COUNTERS.jobs_panicked_total,
            _ => &COUNTERS.jobs_deadline_exceeded_total,
        }
        .fetch_add(1, Relaxed);
    }
    pub(crate) fn job_cancelled() {
        COUNTERS.jobs_cancelled_total.fetch_add(1, Relaxed);
    }
    pub(crate) fn job_fenced() {
        COUNTERS.jobs_fenced_total.fetch_add(1, Relaxed);
    }
    pub(crate) fn job_rejected() {
        COUNTERS.jobs_rejected_total.fetch_add(1, Relaxed);
    }
    pub(crate) fn job_emitted() {
        COUNTERS.jobs_emits_total.fetch_add(1, Relaxed);
    }
    pub(crate) fn jobs_unfinished(n: usize) {
        COUNTERS
            .jobs_unfinished_at_stop_total
            .fetch_add(n as u64, Relaxed);
    }
    /// Every disposal worker was busy at the cap (counted once per episode,
    /// like the `disposal_workers_capped` warning).
    pub(crate) fn disposal_capped() {
        COUNTERS.disposal_workers_capped_total.fetch_add(1, Relaxed);
    }
}

/// Retained-structure gauges: a zero-sized [`Live`](live::Live) field in each
/// structure counts it from construction to drop (no lock, one relaxed
/// atomic at each end, at points that already allocate or free it).
pub(crate) mod live {
    use super::COUNTERS;
    use crate::instrumentation::gauge::*;
    use std::marker::PhantomData;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    pub(crate) trait Gauge {
        fn gauge() -> &'static AtomicU64;
    }
    macro_rules! gauges {
        ($($marker:ident => $field:ident),* $(,)?) => {$(
            impl Gauge for $marker {
                #[inline(always)]
                fn gauge() -> &'static AtomicU64 {
                    &COUNTERS.$field
                }
            }
        )*};
    }
    gauges!(
        ReplySlots => reply_slots_alive,
        ReplyTokens => reply_tokens_alive,
        ReplyRegistries => reply_registries_alive,
        PendingEntries => pending_replies_entries,
        DeadlineEntries => deadline_heap_entries,
        Jobs => jobs_alive,
        Monitors => monitors_alive,
        LinkRecords => link_records_alive,
        Names => registered_names,
        Timers => timers_alive,
    );

    /// One live `G` structure, counted from construction to drop.
    pub(crate) struct Live<G: Gauge>(PhantomData<fn() -> G>);
    impl<G: Gauge> Default for Live<G> {
        #[inline]
        fn default() -> Self {
            G::gauge().fetch_add(1, Relaxed);
            Self(PhantomData)
        }
    }
    impl<G: Gauge> Drop for Live<G> {
        #[inline]
        fn drop(&mut self) {
            G::gauge().fetch_sub(1, Relaxed);
        }
    }
    impl<G: Gauge> std::fmt::Debug for Live<G> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Live")
        }
    }
    /// Structures not owned by one value (map entries): counted in bulk.
    #[inline]
    pub(crate) fn added<G: Gauge>(n: usize) {
        G::gauge().fetch_add(n as u64, Relaxed);
    }
    #[inline]
    pub(crate) fn removed<G: Gauge>(n: usize) {
        G::gauge().fetch_sub(n as u64, Relaxed);
    }
}

#[derive(Clone, Default)]
pub(crate) struct Mailbox(Arc<AtomicU64>);
impl Mailbox {
    pub(crate) fn depth(&self) -> u64 {
        self.0.load(Relaxed)
    }
    pub(crate) fn enqueued(&self) -> MessageObservation {
        self.0.fetch_add(1, Relaxed);
        COUNTERS.mailbox_depth.fetch_add(1, Relaxed);
        MessageObservation {
            mailbox: self.clone(),
            submitted: sample(&MESSAGE_SEQUENCE),
            queued: true,
            rejected: false,
        }
    }
}
pub(crate) fn accepted() {
    COUNTERS.messages_enqueued_total.fetch_add(1, Relaxed);
}
pub(crate) fn reply(delivered: bool) {
    if delivered {
        &COUNTERS.replies_sent_total
    } else {
        &COUNTERS.reply_receivers_dropped_total
    }
    .fetch_add(1, Relaxed);
}
pub(crate) struct MessageObservation {
    mailbox: Mailbox,
    submitted: Option<Instant>,
    queued: bool,
    rejected: bool,
}
impl MessageObservation {
    fn release(&mut self) {
        self.queued = false;
        self.mailbox.0.fetch_sub(1, Relaxed);
        COUNTERS.mailbox_depth.fetch_sub(1, Relaxed);
    }
    pub(crate) fn begin(mut self) -> HandlerObservation {
        self.release();
        COUNTERS.messages_handled_total.fetch_add(1, Relaxed);
        COUNTERS.handlers_active.fetch_add(1, Relaxed);
        let began = self.submitted.map(|submitted| {
            let now = Instant::now();
            QUEUE_WAIT.record(now.duration_since(submitted));
            now
        });
        HandlerObservation {
            began,
            completed: false,
        }
    }
    pub(crate) fn reject(mut self) {
        self.rejected = true;
    }
}
impl Drop for MessageObservation {
    fn drop(&mut self) {
        if self.queued {
            self.release();
            if self.rejected {
                &COUNTERS.messages_rejected_total
            } else {
                &COUNTERS.messages_discarded_total
            }
            .fetch_add(1, Relaxed);
        }
    }
}
pub(crate) struct HandlerObservation {
    began: Option<Instant>,
    completed: bool,
}
impl HandlerObservation {
    pub(crate) fn finish(mut self, panicked: bool) {
        self.completed = true;
        if panicked {
            &COUNTERS.handlers_panicked_total
        } else {
            &COUNTERS.handlers_completed_total
        }
        .fetch_add(1, Relaxed);
    }
}
impl Drop for HandlerObservation {
    fn drop(&mut self) {
        COUNTERS.handlers_active.fetch_sub(1, Relaxed);
        if !self.completed {
            COUNTERS.handlers_aborted_total.fetch_add(1, Relaxed);
        }
        if let Some(began) = self.began {
            HANDLER_DURATION.record(began.elapsed());
        }
    }
}
pub(crate) struct ActorObservation {
    finished: bool,
}
impl ActorObservation {
    pub(crate) fn new() -> Self {
        let _ = configuration();
        COUNTERS.actors_spawned_total.fetch_add(1, Relaxed);
        COUNTERS.actors_active.fetch_add(1, Relaxed);
        Self { finished: false }
    }
    pub(crate) fn finish(&mut self, reason: &ExitReason) {
        if self.finished {
            return;
        }
        self.finished = true;
        COUNTERS.actors_active.fetch_sub(1, Relaxed);
        match reason {
            ExitReason::Normal => &COUNTERS.actors_exited_normal_total,
            ExitReason::Shutdown(_) => &COUNTERS.actors_exited_shutdown_total,
            ExitReason::Panic(_) => &COUNTERS.actors_exited_panic_total,
            ExitReason::Kill => &COUNTERS.actors_exited_kill_total,
            ExitReason::Killed => &COUNTERS.actors_exited_killed_total,
            ExitReason::NoProc => &COUNTERS.actors_exited_noproc_total,
        }
        .fetch_add(1, Relaxed);
    }
}
impl Drop for ActorObservation {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(&ExitReason::Killed);
        }
    }
}
pub(crate) struct RequestObservation {
    began: Option<Instant>,
    finished: bool,
}
impl RequestObservation {
    pub(crate) fn new() -> Self {
        COUNTERS.requests_started_total.fetch_add(1, Relaxed);
        COUNTERS.requests_active.fetch_add(1, Relaxed);
        Self {
            began: sample(&REQUEST_SEQUENCE),
            finished: false,
        }
    }
    pub(crate) fn finish<T>(mut self, result: &Result<T, ActorError>) {
        self.finished = true;
        match result {
            Ok(_) => &COUNTERS.requests_replied_total,
            Err(ActorError::RequestTimeout) => &COUNTERS.requests_timed_out_total,
            Err(ActorError::ActorStopped(_)) => &COUNTERS.requests_actor_stopped_total,
            Err(ActorError::NoProc) => &COUNTERS.requests_noproc_total,
            Err(ActorError::ReplyDropped) => &COUNTERS.requests_reply_dropped_total,
            Err(ActorError::Overloaded) => &COUNTERS.requests_overloaded_total,
            // Only status turns answer it, and they bypass request
            // accounting (introspection I4).
            Err(ActorError::CallbackFailed) => return,
        }
        .fetch_add(1, Relaxed);
    }
}
impl Drop for RequestObservation {
    fn drop(&mut self) {
        COUNTERS.requests_active.fetch_sub(1, Relaxed);
        if !self.finished {
            COUNTERS.requests_cancelled_total.fetch_add(1, Relaxed);
        }
        if let Some(began) = self.began {
            REQUEST_LATENCY.record(began.elapsed());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn histogram_boundaries_and_overflow_bucket() {
        let histogram = Histogram::new();
        for ns in [0, 1_000, 1_001, 2_000, u64::MAX] {
            histogram.record(std::time::Duration::from_nanos(ns));
        }
        let s = histogram.snapshot();
        assert_eq!(s.count, 5);
        assert_eq!(s.buckets[0], 2);
        assert_eq!(s.buckets[1], 2);
        assert_eq!(s.buckets[31], 1);
        assert_eq!(s.buckets.iter().sum::<u64>(), s.count);
        assert_eq!(s.max_ns, u64::MAX);
        assert_eq!(s.sum_ns, u64::MAX);
        assert!(BUCKET_BOUNDS_NS.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
