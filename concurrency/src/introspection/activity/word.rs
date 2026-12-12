//! The activity word's protocol (docs/design/introspection.md, "The activity
//! word and the kill protocol"): the run loop's begin, poll stamps, end swap
//! and death swap, the watchdog's fenced-kill CAS, and the seqlock read.
//! Free of the clock and the interner, so `tests/activity_slot_loom.rs`
//! compiles this file with Loom's atomics and checks the exact protocol.
//!
//! Word layout: `turn_id:56 | kill:1 | open:1 | kind:3 | spare:3`. The run
//! loop is the only writer of `tag`, `since`, `poll` and of `word` except
//! for the kill bit, which only the fenced kill's CAS sets, and only on an
//! open word.

use super::sync::{fence, AtomicU64, Ordering};

pub(crate) const TURN_SHIFT: u32 = 8;
pub(crate) const KILL: u64 = 1 << 7;
pub(crate) const OPEN: u64 = 1 << 6;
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
    pub(crate) fn from_bits(bits: u64) -> Self {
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

    /// Message and `exit_received` turns name what they handle.
    pub(crate) fn writes_tag(self) -> bool {
        matches!(self, Kind::MessageTurn | Kind::ExitReceived)
    }
}

#[inline]
pub(crate) fn word(turn: u64, open: bool, kind: Kind) -> u64 {
    (turn << TURN_SHIFT) | if open { OPEN } else { 0 } | ((kind as u64) << KIND_SHIFT)
}

#[inline]
pub(crate) fn turn_of(word: u64) -> u64 {
    word >> TURN_SHIFT
}

/// The word an end or death swap replaced carries a committed fenced kill:
/// the caller records `Killed` before anything else (I9).
#[inline]
pub(crate) fn kill_committed(replaced: u64) -> bool {
    replaced & KILL != 0
}

// The poll word: poll_count:23 | in_poll:1 | poll_stamp_ms:40

pub(crate) const STAMP_MASK: u64 = (1 << 40) - 1;
pub(crate) const IN_POLL: u64 = 1 << 40;
pub(crate) const COUNT_SHIFT: u32 = 41;

#[inline]
pub(crate) fn poll_word(count: u64, in_poll: bool, stamp: u64) -> u64 {
    (count << COUNT_SHIFT) | if in_poll { IN_POLL } else { 0 } | (stamp & STAMP_MASK)
}

/// The words of one activity slot, each its own atomic.
pub(crate) struct Words {
    pub(crate) word: AtomicU64,
    /// turn_id_low:32 | interned message type:32 (message kinds only).
    pub(crate) tag: AtomicU64,
    /// Coarse clock (ms) at activity begin; 0 = the clock had not started.
    pub(crate) since: AtomicU64,
    pub(crate) poll: AtomicU64,
}

impl Default for Words {
    fn default() -> Self {
        Self {
            word: AtomicU64::new(0),
            tag: AtomicU64::new(0),
            since: AtomicU64::new(0),
            poll: AtomicU64::new(0),
        }
    }
}

/// Why a fenced kill's commit did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitRefused {
    /// The observed activity ended, or another began (the word differs).
    Moved,
    /// A kill is already committed on that activity.
    AlreadyKilled,
    /// The actor is past its death point.
    Dead,
    /// The turn id is saturated at [`MAX_TURN`]: consecutive activities of
    /// one kind would have identical words, so a stale observation could
    /// commit on a later activity. Such a slot is never killed (the design's
    /// finite-identifier rule).
    Exhausted,
}

impl Words {
    // ----- writer (the run loop) -----

    /// Begin the next activity of `kind`; returns its turn id. `tag`: a
    /// message kind's interned type. Nothing begins after D.
    #[inline]
    pub(crate) fn begin(&self, kind: Kind, tag: Option<u32>, now: u64) -> u64 {
        let previous = self.word.load(Ordering::Relaxed);
        if Kind::from_bits(previous) == Kind::Dead {
            return turn_of(previous);
        }
        let turn = turn_of(previous).saturating_add(1).min(MAX_TURN);
        // Orders this activity's payload stores after the previous end's
        // swap (a seqlock writer, Boehm 2012).
        fence(Ordering::Release);
        if let Some(tag) = tag {
            debug_assert!(kind.writes_tag());
            self.tag
                .store(((turn & 0xffff_ffff) << 32) | tag as u64, Ordering::Relaxed);
        }
        self.since.store(now, Ordering::Relaxed);
        self.poll.store(0, Ordering::Relaxed);
        // The word is closed here (only an open word takes a kill bit, and
        // the previous activity's end swap cleared it), so a store suffices.
        self.word.store(word(turn, true, kind), Ordering::Release);
        turn
    }

    /// End the current activity; returns the word it replaced. A swap, not
    /// a store: a kill committed on the activity until this instant is in
    /// the returned word ([`kill_committed`]), and never lost.
    #[inline]
    pub(crate) fn end(&self) -> u64 {
        let current = self.word.load(Ordering::Relaxed);
        if Kind::from_bits(current) == Kind::Dead {
            return current;
        }
        self.word
            .swap(word(turn_of(current), false, Kind::Idle), Ordering::AcqRel)
    }

    /// The death point (or a runtime drop's swap): DEAD for good, keeping
    /// the last turn id; returns the word it replaced (an open activity's
    /// committed kill included). No commit can happen after it.
    pub(crate) fn die(&self) -> u64 {
        let current = self.word.load(Ordering::Relaxed);
        if Kind::from_bits(current) == Kind::Dead {
            return current;
        }
        self.word
            .swap(word(turn_of(current), false, Kind::Dead), Ordering::AcqRel)
    }

    /// Before one poll: the new poll word (pass it to [`poll_end`](Self::poll_end)).
    #[inline]
    pub(crate) fn poll_begin(&self, now: u64) -> u64 {
        let count = (self.poll.load(Ordering::Relaxed) >> COUNT_SHIFT).wrapping_add(1);
        let word = poll_word(count, true, now);
        self.poll.store(word, Ordering::Relaxed);
        word
    }

    #[inline]
    pub(crate) fn poll_end(&self, began: u64) {
        self.poll.store(began & !IN_POLL, Ordering::Relaxed);
    }

    // ----- the fenced kill (the watchdog) -----

    /// Commit a kill on the activity `observed` was read from: one CAS from
    /// `(N, open, kill=0)` to `(N, open, kill=1)`. It fails, with no effect,
    /// when that activity ended, another began, the word is DEAD, a kill
    /// is already committed, or the turn id is saturated (no CAS then).
    /// Returns the word the CAS found.
    pub(crate) fn commit_kill(&self, observed: u64) -> Result<u64, (CommitRefused, u64)> {
        if Kind::from_bits(observed) == Kind::Dead {
            return Err((CommitRefused::Dead, observed));
        }
        if observed & OPEN == 0 {
            return Err((CommitRefused::Moved, observed));
        }
        if turn_of(observed) >= MAX_TURN {
            return Err((CommitRefused::Exhausted, observed));
        }
        let expected = observed & !KILL;
        match self.word.compare_exchange(
            expected,
            expected | KILL,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(found) => Ok(found),
            Err(found) if Kind::from_bits(found) == Kind::Dead => Err((CommitRefused::Dead, found)),
            Err(found) if found == expected | KILL => Err((CommitRefused::AlreadyKilled, found)),
            Err(found) => Err((CommitRefused::Moved, found)),
        }
    }

    // ----- readers -----

    /// The seqlock read, at most three tries.
    pub(crate) fn read(&self) -> Option<Read> {
        for _ in 0..3 {
            let w1 = self.word.load(Ordering::Acquire);
            let tag = self.tag.load(Ordering::Relaxed);
            let since = self.since.load(Ordering::Relaxed);
            let poll = self.poll.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            let w2 = self.word.load(Ordering::Relaxed);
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

    /// Whether the word is DEAD.
    pub(crate) fn is_dead(&self) -> bool {
        Kind::from_bits(self.word.load(Ordering::Acquire)) == Kind::Dead
    }
}

/// One accepted seqlock read.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Read {
    pub(crate) word: u64,
    pub(crate) tag: u64,
    pub(crate) since: u64,
    pub(crate) poll: u64,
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

    /// A fenced kill is committed on the open activity.
    pub(crate) fn kill_pending(&self) -> bool {
        self.is_open() && self.word & KILL != 0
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

    /// The interned message type of the tag (0 = none).
    pub(crate) fn tag_type(&self) -> u32 {
        (self.tag & 0xffff_ffff) as u32
    }

    /// The poll word of an open activity inside a poll: the same value
    /// across samples means the same poll is still running.
    pub(crate) fn open_poll(&self) -> Option<u64> {
        (self.is_open() && self.poll & IN_POLL != 0).then_some(self.poll)
    }
}
