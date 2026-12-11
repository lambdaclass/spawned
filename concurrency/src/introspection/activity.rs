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
//! The kill bit is reserved in the word layout; the fenced kill that sets it
//! is step 4 of the design. Every end of an activity already returns the
//! previous word, so step 4 only has to act on it.

// Poll stamps are written only by tasks-mode run loops.
#![cfg_attr(not(feature = "async"), allow(dead_code))]

use super::{Activity, ActivityKind, Field, MailboxCounts, PollState, TurnId, Unavailable};
use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

// ---------------------------------------------------------------------------
// The activity word: turn_id:56 | kill:1 | open:1 | kind:3 | spare:3
// ---------------------------------------------------------------------------

const TURN_SHIFT: u32 = 8;
const KILL: u64 = 1 << 7;
const OPEN: u64 = 1 << 6;
const KIND_SHIFT: u32 = 3;
const KIND_MASK: u64 = 0b111 << KIND_SHIFT;
/// The largest turn id; a run loop that reaches it stops publishing new ids.
pub(crate) const MAX_TURN: u64 = (1 << 56) - 1;

/// Activity kinds as stored in the word (`DEAD` keeps the last turn id).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Kind {
    Idle = 0,
    Started = 1,
    MessageTurn = 2,
    ExitReceived = 3,
    Status = 4,
    Stopped = 5,
    Dead = 7,
}

impl Kind {
    fn from_bits(bits: u64) -> Self {
        match (bits & KIND_MASK) >> KIND_SHIFT {
            1 => Kind::Started,
            2 => Kind::MessageTurn,
            3 => Kind::ExitReceived,
            4 => Kind::Status,
            5 => Kind::Stopped,
            7 => Kind::Dead,
            _ => Kind::Idle,
        }
    }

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

    /// Message and `exit_received` turns name what they handle.
    fn writes_tag(self) -> bool {
        matches!(self, Kind::MessageTurn | Kind::ExitReceived)
    }
}

#[inline]
fn word(turn: u64, open: bool, kind: Kind) -> u64 {
    (turn << TURN_SHIFT) | if open { OPEN } else { 0 } | ((kind as u64) << KIND_SHIFT)
}

#[inline]
fn turn_of(word: u64) -> u64 {
    word >> TURN_SHIFT
}

// ---------------------------------------------------------------------------
// The poll word: poll_count:23 | in_poll:1 | poll_stamp_ms:40
// ---------------------------------------------------------------------------

const STAMP_MASK: u64 = (1 << 40) - 1;
const IN_POLL: u64 = 1 << 40;
const COUNT_SHIFT: u32 = 41;

#[inline]
fn poll_word(count: u64, in_poll: bool, stamp: u64) -> u64 {
    (count << COUNT_SHIFT) | if in_poll { IN_POLL } else { 0 } | (stamp & STAMP_MASK)
}

// ---------------------------------------------------------------------------
// The slot
// ---------------------------------------------------------------------------

/// The run loop's line: written once per activity (and per poll).
#[repr(align(128))]
#[derive(Default)]
struct RunLine {
    word: AtomicU64,
    /// turn_id_low:32 | interned message type:32 (message kinds only).
    tag: AtomicU64,
    /// Coarse clock (ms) at activity begin; 0 = the clock had not started.
    since: AtomicU64,
    poll: AtomicU64,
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
        let run = &self.run;
        let previous = run.word.load(Ordering::Relaxed);
        if Kind::from_bits(previous) == Kind::Dead {
            return turn_of(previous);
        }
        let turn = turn_of(previous).saturating_add(1).min(MAX_TURN);
        let kind = match what {
            Begin::Started => Kind::Started,
            Begin::Message(kind, _) => kind,
            Begin::Status => Kind::Status,
            Begin::Stopped => Kind::Stopped,
        };
        let now = clock::now_ms();
        // Orders this activity's payload stores after the previous end's
        // swap (a seqlock writer, Boehm 2012).
        fence(Ordering::Release);
        if let Begin::Message(kind, message) = what {
            debug_assert!(kind.writes_tag());
            let tag = cache.tag(message);
            run.tag
                .store(((turn & 0xffff_ffff) << 32) | tag as u64, Ordering::Relaxed);
        }
        run.since.store(now, Ordering::Relaxed);
        run.poll.store(0, Ordering::Relaxed);
        run.word.store(word(turn, true, kind), Ordering::Release);
        turn
    }

    /// End the current activity; returns the word it replaced (its kill
    /// bit is the fenced kill's, consumed from step 4 on).
    pub(crate) fn end(&self) -> u64 {
        let run = &self.run;
        let current = run.word.load(Ordering::Relaxed);
        if Kind::from_bits(current) == Kind::Dead {
            return current;
        }
        run.word
            .swap(word(turn_of(current), false, Kind::Idle), Ordering::AcqRel)
    }

    /// Before one poll of the current async activity; returns the word to
    /// pass to [`poll_end`](Self::poll_end).
    #[inline]
    pub(crate) fn poll_begin(&self) -> u64 {
        let run = &self.run;
        let count = (run.poll.load(Ordering::Relaxed) >> COUNT_SHIFT).wrapping_add(1);
        let word = poll_word(count, true, clock::now_ms());
        run.poll.store(word, Ordering::Relaxed);
        word
    }

    /// After that poll: the same count and stamp, out of the poll (a
    /// suspended activity reports no poll age, so no clock read).
    #[inline]
    pub(crate) fn poll_end(&self, began: u64) {
        self.run.poll.store(began & !IN_POLL, Ordering::Relaxed);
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

    /// The death point D: the word is DEAD for good, keeping the last turn
    /// id. Returns the word it replaced.
    pub(crate) fn die(&self) -> u64 {
        let run = &self.run;
        let current = run.word.load(Ordering::Relaxed);
        if Kind::from_bits(current) == Kind::Dead {
            return current;
        }
        run.word
            .swap(word(turn_of(current), false, Kind::Dead), Ordering::AcqRel)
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
        let dead = Kind::from_bits(run.word.load(Ordering::Acquire)) == Kind::Dead;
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
        let run = &self.run;
        for _ in 0..3 {
            let w1 = run.word.load(Ordering::Acquire);
            let tag = run.tag.load(Ordering::Relaxed);
            let since = run.since.load(Ordering::Relaxed);
            let poll = run.poll.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            let w2 = run.word.load(Ordering::Relaxed);
            if (w1 & !KILL) != (w2 & !KILL) {
                continue;
            }
            // A tag stamped ahead of w1 belongs to an activity not yet
            // published: retry (the design's round-three race).
            let tag_turn = (tag >> 32) as u32;
            let word_turn = turn_of(w1) as u32;
            if tag != 0 && (tag_turn.wrapping_sub(word_turn) as i32) > 0 {
                continue;
            }
            return Some(Read {
                word: w1,
                tag,
                since,
                poll,
            });
        }
        None
    }
}

/// One accepted seqlock read.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Read {
    word: u64,
    tag: u64,
    since: u64,
    poll: u64,
}

impl Read {
    pub(crate) fn turn(&self) -> u64 {
        turn_of(self.word)
    }

    pub(crate) fn is_open(&self) -> bool {
        self.word & OPEN != 0
    }

    pub(crate) fn is_dead(&self) -> bool {
        Kind::from_bits(self.word) == Kind::Dead
    }

    pub(crate) fn kind(&self) -> Kind {
        if self.is_open() {
            Kind::from_bits(self.word)
        } else if self.is_dead() {
            Kind::Dead
        } else {
            Kind::Idle
        }
    }

    /// The poll word of an open activity inside a poll: the same value
    /// across samples means the same poll is still running.
    pub(crate) fn open_poll(&self) -> Option<u64> {
        (self.is_open() && self.poll & IN_POLL != 0).then_some(self.poll)
    }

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
        let poll = (polled && open).then(|| {
            if self.poll & IN_POLL != 0 {
                let stamp = self.poll & STAMP_MASK;
                PollState::InPoll {
                    age: Duration::from_millis(if stamp == 0 {
                        0
                    } else {
                        now.saturating_sub(stamp)
                    }),
                }
            } else {
                PollState::Suspended
            }
        });
        Activity {
            kind: self.kind().public(),
            turn: TurnId(self.turn()),
            message: interner::name((self.tag & 0xffff_ffff) as u32),
            age: age(self.since),
            poll,
            kill_pending: open && self.word & KILL != 0,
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
        slot.run.tag.store((1u64 << 32) | 1, Ordering::Relaxed);
        assert!(slot.read().is_none());
        assert_eq!(
            slot.activity(false),
            Field::Unavailable(Unavailable::ReadContended)
        );
        slot.run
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
            .word
            .store(word(MAX_TURN, false, Kind::Idle), Ordering::Relaxed);
        assert_eq!(slot.begin(Begin::Started, &mut cache), MAX_TURN);
        slot.end();
        assert_eq!(slot.read().unwrap().turn(), MAX_TURN);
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
