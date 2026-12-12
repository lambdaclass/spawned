//! Tier 1 (`introspection` feature): the per-actor activity slot, the
//! mailbox counters, the coarse clock and the message-type interner
//! (docs/design/introspection.md, "Tier 1: the activity slot" and "The
//! activity word and the kill protocol").
//!
//! The run loop is the only writer of the slot. Readers (`info()`, the
//! console, the watchdog) take a seqlock read of `word`, `tag`, `since` and
//! `poll`: a read is accepted only when `word` is the same before and after
//! the payload loads (ignoring the kill bit) and the tag's turn is not ahead
//! of the word's, and is retried at most three times before it reports
//! [`Unavailable::ReadContended`].
//!
//! The word protocol (begin, poll stamps, the end and death swaps, the
//! fenced kill's commit CAS and the seqlock read) is in [`word`], which
//! `tests/activity_slot_loom.rs` checks with Loom. Every end of an activity
//! returns the word it replaced; a kill bit in it is a committed fenced kill,
//! which the run loop records as `Killed` before anything else (I9).

// Poll stamps are written only by tasks-mode run loops.
#![cfg_attr(not(feature = "async"), allow(dead_code))]

use super::{Activity, ActivityKind, Field, MailboxCounts, PollState, TurnId, Unavailable};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

/// The word protocol's atomics: std's here, Loom's in the Loom harness.
mod sync {
    pub(crate) use std::sync::atomic::{fence, AtomicU64, Ordering};
}
/// The word protocol (Loom-checked core).
pub(crate) mod word;
pub(crate) use word::{kill_committed, CommitRefused, Kind, Read};
#[cfg(test)]
use word::{poll_word, word, COUNT_SHIFT, IN_POLL, MAX_TURN, STAMP_MASK};
use word::{Words, STAMP_MASK as POLL_STAMP_MASK};

impl Kind {
    fn public(self) -> ActivityKind {
        match self {
            Kind::Started => ActivityKind::Started,
            Kind::MessageTurn => ActivityKind::MessageTurn,
            Kind::ExitReceived => ActivityKind::ExitReceived,
            Kind::Status => ActivityKind::Status,
            Kind::Stopped => ActivityKind::Stopped,
            Kind::Idle | Kind::Dead => ActivityKind::Idle,
        }
    }
}

// ---------------------------------------------------------------------------
// The slot
// ---------------------------------------------------------------------------

/// The run loop's line: written once per activity (and per poll).
#[repr(align(128))]
#[derive(Default)]
struct RunLine {
    /// `word`, `tag`, `since`, `poll`: the Loom-checked protocol.
    words: Words,
    /// 0 = off, else the console session tracing this actor (the console
    /// owns it; read at activity ends from step 5 on).
    #[allow(dead_code)]
    trace: AtomicU32,
    dequeued: AtomicU64,
    discarded: AtomicU64,
}

/// Senders' line, apart from the run loop's.
#[repr(align(128))]
#[derive(Default)]
struct SendLine {
    accepted: AtomicU64,
}

/// One actor's tier 1 state: its activity and mailbox counters.
#[derive(Default)]
pub(crate) struct ActivitySlot {
    run: RunLine,
    send: SendLine,
}

/// Shared by the mailbox (senders and the receiver) and the actor's
/// introspection metadata.
pub(crate) type Slot = Arc<ActivitySlot>;

/// A new slot, starting the coarse clock if it has not started.
pub(crate) fn new_slot() -> Slot {
    clock::ensure_started();
    Arc::new(ActivitySlot::default())
}

/// What a writer begins.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Begin {
    Started,
    /// A message turn or an `exit_received` turn, and its message type.
    Message(Kind, &'static str),
    Status,
    Stopped,
}

impl ActivitySlot {
    // ----- writer (the run loop) -----

    /// Begin the next activity; returns its turn id.
    #[inline]
    pub(crate) fn begin(&self, what: Begin, cache: &mut TagCache) -> u64 {
        let (kind, tag) = match what {
            Begin::Started => (Kind::Started, None),
            Begin::Message(kind, message) => (kind, Some(cache.tag(message))),
            Begin::Status => (Kind::Status, None),
            Begin::Stopped => (Kind::Stopped, None),
        };
        self.run.words.begin(kind, tag, clock::now_ms())
    }

    /// End the current activity; returns the word it replaced. Its kill bit
    /// ([`kill_committed`]) is a committed fenced kill: the run loop records
    /// `Killed` before anything else (`introspection::end_activity`).
    pub(crate) fn end(&self) -> u64 {
        self.run.words.end()
    }

    /// Before one poll of the current async activity; returns the word to
    /// pass to [`poll_end`](Self::poll_end).
    #[inline]
    pub(crate) fn poll_begin(&self) -> u64 {
        self.run.words.poll_begin(clock::now_ms())
    }

    /// After that poll: the same count and stamp, out of the poll (a
    /// suspended activity reports no poll age, so no clock read).
    #[inline]
    pub(crate) fn poll_end(&self, began: u64) {
        self.run.words.poll_end(began);
    }

    /// One more envelope taken from the mailbox for dispatch.
    #[inline]
    pub(crate) fn dequeued(&self) {
        let run = &self.run;
        run.dequeued
            .store(run.dequeued.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    }

    /// `n` queued envelopes destroyed undispatched (stop, death).
    pub(crate) fn discarded(&self, n: usize) {
        if n > 0 {
            self.run.discarded.fetch_add(n as u64, Ordering::Relaxed);
        }
    }

    /// The death point D, or a runtime drop's swap before it: the word is
    /// DEAD for good, keeping the last turn id. Returns the word it replaced
    /// (an open activity's committed kill included).
    pub(crate) fn die(&self) -> u64 {
        self.run.words.die()
    }

    // ----- the fenced kill (the watchdog) -----

    /// Commit a fenced kill on the open activity of `observed` (design, "The
    /// fenced kill", step 2): one CAS that sets the kill bit only if the
    /// word is still that open activity without one. On success the caller
    /// records `Killed` on the exit request; on failure nothing happens.
    pub(crate) fn commit_kill(&self, observed: &Read) -> Result<u64, (CommitRefused, u64)> {
        self.run.words.commit_kill(observed.word)
    }

    // ----- senders -----

    /// A send was accepted by the mailbox.
    #[inline]
    pub(crate) fn accepted(&self) {
        self.send.accepted.fetch_add(1, Ordering::Relaxed);
    }

    // ----- readers -----

    /// The mailbox counters. `len` reads 0 from D.
    pub(crate) fn mailbox(&self) -> MailboxCounts {
        let run = &self.run;
        let dead = run.words.is_dead();
        let accepted = self.send.accepted.load(Ordering::Relaxed);
        let dequeued = run.dequeued.load(Ordering::Relaxed);
        let discarded = run.discarded.load(Ordering::Relaxed);
        MailboxCounts {
            len: if dead {
                0
            } else {
                accepted.saturating_sub(dequeued).saturating_sub(discarded)
            },
            accepted,
            dequeued,
            discarded,
        }
    }

    /// The current or last activity, from one seqlock read. `polled`: the
    /// actor's turns are futures (tasks mode), so a poll state is reported.
    pub(crate) fn activity(&self, polled: bool) -> Field<Activity> {
        match self.read() {
            Some(read) => Field::Value(read.activity(polled)),
            None => Field::Unavailable(Unavailable::ReadContended),
        }
    }

    /// The open message turn, if any: its message type and stamp age (the
    /// `ShutdownReport` diagnostic). Hooks and status turns report none.
    pub(crate) fn open_message(&self) -> Option<(&'static str, Option<Duration>)> {
        let read = self.read()?;
        if !matches!(read.kind(), Kind::MessageTurn | Kind::ExitReceived) {
            return None;
        }
        let activity = read.activity(false);
        Some((activity.message?, activity.age.value().copied()))
    }

    /// The raw seqlock read.
    pub(crate) fn read(&self) -> Option<Read> {
        self.run.words.read()
    }
}

impl Read {
    pub(crate) fn activity(&self, polled: bool) -> Activity {
        let now = clock::now_ms();
        let age = |stamp: u64| -> Field<Duration> {
            if stamp == 0 {
                Field::Unavailable(Unavailable::ClockNotStarted)
            } else {
                Field::Value(Duration::from_millis(now.saturating_sub(stamp)))
            }
        };
        let open = self.is_open();
        let poll = (polled && open).then(|| match self.open_poll() {
            Some(poll) => {
                let stamp = poll & POLL_STAMP_MASK;
                PollState::InPoll {
                    age: Duration::from_millis(if stamp == 0 {
                        0
                    } else {
                        now.saturating_sub(stamp)
                    }),
                }
            }
            None => PollState::Suspended,
        });
        Activity {
            kind: self.kind().public(),
            turn: TurnId(self.turn()),
            message: interner::name(self.tag_type()),
            age: age(self.since),
            poll,
            kill_pending: self.kill_pending(),
        }
    }
}

// ---------------------------------------------------------------------------
// Message-type interner
// ---------------------------------------------------------------------------

/// A run loop's cache of interned message types: direct-mapped by the
/// `type_name` pointer, compared by pointer and length (no `unsafe`). A
/// miss takes the interner's lock and may allocate, once per message type
/// per actor instance.
#[derive(Default)]
pub(crate) struct TagCache {
    entries: [(usize, usize, u32); 8],
}

impl TagCache {
    #[inline]
    pub(crate) fn tag(&mut self, name: &'static str) -> u32 {
        let key = name.as_ptr() as usize;
        let entry = &mut self.entries[(key >> 3) & 7];
        if entry.0 == key && entry.1 == name.len() && entry.2 != 0 {
            return entry.2;
        }
        Self::miss(entry, name)
    }

    /// The interner's lock, off the dispatch path's code.
    #[cold]
    #[inline(never)]
    fn miss(entry: &mut (usize, usize, u32), name: &'static str) -> u32 {
        let tag = interner::intern(name);
        *entry = (name.as_ptr() as usize, name.len(), tag);
        tag
    }
}

pub(crate) mod interner {
    use super::*;
    use std::collections::BTreeMap;

    struct Interner {
        /// Index `i` is tag `i + 1`; tag 0 is "no message".
        names: RwLock<Vec<&'static str>>,
        tags: Mutex<BTreeMap<&'static str, u32>>,
    }

    fn get() -> &'static Interner {
        static INTERNER: OnceLock<Interner> = OnceLock::new();
        INTERNER.get_or_init(|| Interner {
            names: RwLock::new(Vec::new()),
            tags: Mutex::new(BTreeMap::new()),
        })
    }

    /// The tag of `name` (by content: equal names from two crates share
    /// one tag). Saturates at `u32::MAX` distinct names.
    pub(crate) fn intern(name: &'static str) -> u32 {
        let interner = get();
        let mut tags = interner.tags.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(tag) = tags.get(name) {
            return *tag;
        }
        let mut names = interner.names.write().unwrap_or_else(|p| p.into_inner());
        if names.len() >= (u32::MAX - 1) as usize {
            return 0;
        }
        names.push(name);
        let tag = names.len() as u32;
        tags.insert(name, tag);
        tag
    }

    pub(crate) fn name(tag: u32) -> Option<&'static str> {
        let index = (tag as usize).checked_sub(1)?;
        get()
            .names
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(index)
            .copied()
    }
}

// ---------------------------------------------------------------------------
// The coarse clock
// ---------------------------------------------------------------------------

/// A process-wide millisecond clock for display only (design decision 4):
/// turns stamp it with one relaxed load. 0 means "not started". Under the
/// simulator it is virtual time, read directly (no thread).
pub(crate) mod clock {
    #[cfg(not(spawned_sim))]
    use super::*;

    /// The clock's cadence.
    #[cfg(not(spawned_sim))]
    pub(crate) const TICK: std::time::Duration = std::time::Duration::from_millis(5);

    #[cfg(not(spawned_sim))]
    static NOW_MS: AtomicU64 = AtomicU64::new(0);

    /// Milliseconds since the runtime's epoch, plus one (so a started clock
    /// never reads 0).
    #[cfg(not(spawned_sim))]
    fn read_ms() -> u64 {
        spawned_rt::time::now_ticks() / 1_000_000 + 1
    }

    /// Start the clock thread once. A failure to spawn leaves the clock at
    /// 0: ages read `ClockNotStarted`, never a false value.
    pub(crate) fn ensure_started() {
        #[cfg(not(spawned_sim))]
        {
            static STARTED: OnceLock<()> = OnceLock::new();
            STARTED.get_or_init(|| {
                let spawned = std::thread::Builder::new()
                    .name("spawned-clock".into())
                    .spawn(|| loop {
                        NOW_MS.store(read_ms(), Ordering::Relaxed);
                        std::thread::sleep(TICK);
                    });
                if let Err(error) = spawned {
                    tracing::warn!(target: "spawned::introspection", %error,
                        "the introspection clock thread could not start; activity ages read unknown");
                }
            });
        }
    }

    /// The coarse clock now (0: not started).
    #[inline]
    pub(crate) fn now_ms() -> u64 {
        #[cfg(not(spawned_sim))]
        {
            NOW_MS.load(Ordering::Relaxed)
        }
        #[cfg(spawned_sim)]
        {
            spawned_rt::time::now_ticks() / 1_000_000 + 1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_end_and_die_move_the_word() {
        let slot = ActivitySlot::default();
        let mut cache = TagCache::default();
        assert_eq!(slot.read().unwrap().turn(), 0);
        assert_eq!(slot.read().unwrap().kind(), Kind::Idle);

        assert_eq!(slot.begin(Begin::Started, &mut cache), 1);
        let read = slot.read().unwrap();
        assert!(read.is_open());
        assert_eq!(read.kind(), Kind::Started);
        slot.end();

        let turn = slot.begin(Begin::Message(Kind::MessageTurn, "app::Ping"), &mut cache);
        assert_eq!(turn, 2);
        let activity = slot.activity(true).value().cloned().unwrap();
        assert_eq!(activity.kind, ActivityKind::MessageTurn);
        assert_eq!(activity.turn, TurnId(2));
        assert_eq!(activity.message, Some("app::Ping"));
        assert_eq!(activity.poll, Some(PollState::Suspended));
        assert!(!activity.kill_pending);
        let began = slot.poll_begin();
        assert!(matches!(
            slot.activity(true).value().unwrap().poll,
            Some(PollState::InPoll { .. })
        ));
        slot.poll_end(began);
        slot.end();

        // A status turn keeps the last message's tag (behind the word).
        slot.begin(Begin::Status, &mut cache);
        let activity = slot.activity(false).value().cloned().unwrap();
        assert_eq!(activity.kind, ActivityKind::Status);
        assert_eq!(activity.message, Some("app::Ping"));
        assert_eq!(activity.poll, None);
        slot.end();

        let idle = slot.activity(true).value().cloned().unwrap();
        assert_eq!(idle.kind, ActivityKind::Idle);
        assert_eq!(idle.turn, TurnId(3));
        assert_eq!(idle.poll, None);

        slot.die();
        assert!(slot.read().unwrap().is_dead());
        // Nothing begins after D.
        assert_eq!(slot.begin(Begin::Stopped, &mut cache), 3);
        assert!(slot.read().unwrap().is_dead());
    }

    #[test]
    fn a_tag_ahead_of_the_word_is_retried_then_contended() {
        let slot = ActivitySlot::default();
        // Activity 1 wrote its tag but has not published its word.
        slot.run
            .words
            .tag
            .store((1u64 << 32) | 1, Ordering::Relaxed);
        assert!(slot.read().is_none());
        assert_eq!(
            slot.activity(false),
            Field::Unavailable(Unavailable::ReadContended)
        );
        slot.run
            .words
            .word
            .store(word(1, true, Kind::MessageTurn), Ordering::Release);
        assert_eq!(slot.read().unwrap().turn(), 1);
    }

    #[test]
    fn a_stamp_of_zero_is_clock_not_started_never_an_age() {
        let read = Read {
            word: word(2, true, Kind::MessageTurn),
            tag: 0,
            since: 0,
            poll: poll_word(1, true, 0),
        };
        let activity = read.activity(true);
        assert_eq!(
            activity.age,
            Field::Unavailable(Unavailable::ClockNotStarted)
        );
        assert_eq!(
            activity.poll,
            Some(PollState::InPoll {
                age: Duration::ZERO
            })
        );
        assert_eq!(activity.message, None);
    }

    #[test]
    fn turn_ids_saturate_at_the_maximum() {
        let slot = ActivitySlot::default();
        let mut cache = TagCache::default();
        slot.run
            .words
            .word
            .store(word(MAX_TURN, false, Kind::Idle), Ordering::Relaxed);
        assert_eq!(slot.begin(Begin::Started, &mut cache), MAX_TURN);
        slot.end();
        assert_eq!(slot.read().unwrap().turn(), MAX_TURN);
    }

    /// A saturated slot is never killed: two consecutive activities of one
    /// kind have the same word there, so an observation of the first would
    /// otherwise commit on the second (the finite-identifier rule).
    #[test]
    fn a_saturated_slot_takes_no_fenced_kill() {
        let slot = ActivitySlot::default();
        let mut cache = TagCache::default();
        let ping = Begin::Message(Kind::MessageTurn, "app::Ping");
        slot.run
            .words
            .word
            .store(word(MAX_TURN - 2, false, Kind::Idle), Ordering::Relaxed);
        // The last unsaturated id still takes a commit.
        assert_eq!(slot.begin(ping, &mut cache), MAX_TURN - 1);
        assert!(slot.commit_kill(&slot.read().unwrap()).is_ok());
        assert!(kill_committed(slot.end()));
        // Saturated: the first activity is observed, ends, and the next one
        // (same kind, same word) is open when the stale CAS would run.
        assert_eq!(slot.begin(ping, &mut cache), MAX_TURN);
        let stale = slot.read().unwrap();
        assert!(!kill_committed(slot.end()));
        assert_eq!(slot.begin(ping, &mut cache), MAX_TURN);
        assert_eq!(slot.read().unwrap().word, stale.word);
        assert_eq!(
            slot.commit_kill(&stale).unwrap_err().0,
            CommitRefused::Exhausted
        );
        assert!(!slot.read().unwrap().kill_pending());
        assert!(!kill_committed(slot.end()));
    }

    /// The fenced kill's commit: only on the observed open activity,
    /// never twice, never after it ended, after another began or after D;
    /// every end and the death swap return the bit.
    #[test]
    fn the_kill_commit_sets_the_bit_only_on_the_observed_open_activity() {
        let slot = ActivitySlot::default();
        let mut cache = TagCache::default();
        let ping = Begin::Message(Kind::MessageTurn, "app::Ping");

        // Idle: nothing to commit on.
        let idle = slot.read().unwrap();
        assert_eq!(slot.commit_kill(&idle).unwrap_err().0, CommitRefused::Moved);

        // The observed turn is open: the CAS commits once.
        slot.begin(ping, &mut cache);
        let observed = slot.read().unwrap();
        assert!(!observed.kill_pending());
        assert!(slot.commit_kill(&observed).is_ok());
        let after = slot.read().unwrap();
        assert!(after.kill_pending());
        assert_eq!(after.turn(), observed.turn());
        assert!(slot.activity(false).value().unwrap().kill_pending);
        // A second commit on the same activity is refused.
        assert_eq!(
            slot.commit_kill(&observed).unwrap_err().0,
            CommitRefused::AlreadyKilled
        );
        // The end swap returns the bit and clears it.
        assert!(kill_committed(slot.end()));
        assert!(!slot.read().unwrap().kill_pending());

        // The observed activity ended: refused, the word unchanged.
        slot.begin(ping, &mut cache);
        let stale = slot.read().unwrap();
        assert!(!kill_committed(slot.end()));
        let (refused, found) = slot.commit_kill(&stale).unwrap_err();
        assert_eq!(refused, CommitRefused::Moved);
        assert_eq!(found & word::OPEN, 0);
        // A new activity began: the stale observation cannot kill it.
        let turn = slot.begin(ping, &mut cache);
        assert_eq!(
            slot.commit_kill(&stale).unwrap_err().0,
            CommitRefused::Moved
        );
        assert!(!slot.read().unwrap().kill_pending());
        assert!(!kill_committed(slot.end()));

        // Every activity kind takes a commit (started(), status, stopped()).
        for what in [Begin::Started, Begin::Status, Begin::Stopped] {
            slot.begin(what, &mut cache);
            assert!(slot.commit_kill(&slot.read().unwrap()).is_ok());
            assert!(kill_committed(slot.end()));
        }

        // A commit on an open activity survives to the death swap (a
        // runtime drop), which returns it; after D nothing commits.
        slot.begin(ping, &mut cache);
        let open = slot.read().unwrap();
        assert!(open.turn() > turn);
        assert!(slot.commit_kill(&open).is_ok());
        assert!(kill_committed(slot.die()));
        let dead = slot.read().unwrap();
        assert!(dead.is_dead() && !dead.kill_pending());
        assert_eq!(slot.commit_kill(&open).unwrap_err().0, CommitRefused::Dead);
        assert_eq!(slot.commit_kill(&dead).unwrap_err().0, CommitRefused::Dead);
        // The end and death swaps after D return DEAD, never a bit.
        assert!(!kill_committed(slot.end()));
        assert!(!kill_committed(slot.die()));
    }

    /// The reader accepts a word whose kill bit changed between its two
    /// loads (the payload is the same activity's).
    #[test]
    fn a_read_ignores_a_kill_bit_set_between_its_loads() {
        let slot = ActivitySlot::default();
        let mut cache = TagCache::default();
        slot.begin(Begin::Message(Kind::MessageTurn, "app::Ping"), &mut cache);
        let before = slot.read().unwrap();
        slot.commit_kill(&before).unwrap();
        let after = slot.read().unwrap();
        assert_eq!(after.word & !word::KILL, before.word);
        assert_eq!(after.tag, before.tag);
    }

    #[test]
    fn mailbox_counts_and_len_after_death() {
        let slot = ActivitySlot::default();
        for _ in 0..5 {
            slot.accepted();
        }
        slot.dequeued();
        slot.dequeued();
        slot.discarded(1);
        assert_eq!(
            slot.mailbox(),
            MailboxCounts {
                len: 2,
                accepted: 5,
                dequeued: 2,
                discarded: 1
            }
        );
        slot.die();
        assert_eq!(slot.mailbox().len, 0);
        assert_eq!(slot.mailbox().accepted, 5);
    }

    #[test]
    fn interner_and_cache_agree_by_content() {
        let mut cache = TagCache::default();
        let a = cache.tag("x::A");
        assert_eq!(cache.tag("x::A"), a);
        let owned: &'static str = Box::leak(String::from("x::A").into_boxed_str());
        assert_eq!(cache.tag(owned), a);
        assert_eq!(interner::name(a), Some("x::A"));
        assert_eq!(interner::name(0), None);
        assert_ne!(cache.tag("x::B"), a);
    }

    #[test]
    fn poll_words_keep_count_flag_and_stamp_apart() {
        let w = poll_word(5, true, STAMP_MASK + 7);
        assert_eq!(w >> COUNT_SHIFT, 5);
        assert!(w & IN_POLL != 0);
        assert_eq!(w & STAMP_MASK, 6);
    }

    #[test]
    fn the_clock_starts() {
        clock::ensure_started();
        #[cfg(not(spawned_sim))]
        {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while clock::now_ms() == 0 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(clock::now_ms() > 0);
    }
}
