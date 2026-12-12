//! Loom model of the activity word (docs/design/introspection.md, "The
//! activity word and the kill protocol"; I2, I9). The production protocol
//! (`src/introspection/activity/word.rs`) is compiled here with Loom's
//! atomics and fence: the run loop's begin (a release fence, the payload
//! stores, a release store of the word), its poll stamps, the end swap and
//! the death swap; the watchdog's commit CAS; the reader's seqlock read with
//! every field a separate atomic.
//!
//! Properties:
//! - a committed kill is never lost: the end (or death) swap of the very
//!   activity the watchdog observed returns the kill bit, exactly once, and
//!   no other end does (a stale observation never kills the next activity);
//! - a commit happens only on an open word and never after DEAD, nor on a
//!   saturated turn id (where consecutive activities share a word);
//! - an accepted read is never mixed: open, idle or dead, its tag, stamp and
//!   poll word belong to the activity its word names (an idle read that sees
//!   the next activity's tag before its word is retried, never accepted).
//!
//! Run: `RUSTFLAGS="--cfg spawned_scheduler_loom" cargo test --release
//! -p spawned-concurrency --no-default-features --test activity_slot_loom`.
#![cfg(spawned_scheduler_loom)]

mod sync {
    pub(crate) use loom::sync::atomic::{fence, AtomicU64, Ordering};
}

#[allow(dead_code)]
#[deny(clippy::disallowed_types, clippy::disallowed_methods)] // concurrency/clippy.toml
#[path = "../src/introspection/activity/word.rs"]
mod word;

use loom::sync::Arc;
use word::{kill_committed, CommitRefused, Kind, Words, IN_POLL, STAMP_MASK};

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(f);
}

/// Message type tags and begin stamps per activity: activity `n` has tag
/// type `n`, begin stamp `10 * n` and poll stamp `10 * n + 1`.
const fn tag_of(turn: u64) -> u32 {
    turn as u32
}
const fn since_of(turn: u64) -> u64 {
    10 * turn
}
const fn poll_of(turn: u64) -> u64 {
    10 * turn + 1
}

/// The watchdog: observe, then commit on what it observed (if open).
/// Returns the observed turn when the commit succeeded.
fn watchdog(words: &Words) -> Option<u64> {
    let read = words.read()?;
    if !read.is_open() {
        return None;
    }
    match words.commit_kill(read.word) {
        Ok(found) => {
            // The CAS found exactly the observed open activity.
            assert_eq!(found, read.word);
            Some(read.turn())
        }
        Err((refused, found)) => {
            // A refusal names a real reason.
            match refused {
                CommitRefused::Dead => assert_eq!(Kind::from_bits(found), Kind::Dead),
                CommitRefused::AlreadyKilled => assert!(kill_committed(found)),
                CommitRefused::Moved => assert_ne!(found & !word::KILL, read.word),
                CommitRefused::Exhausted => assert_eq!(word::turn_of(found), word::MAX_TURN),
            }
            None
        }
    }
}

/// One message activity of the run loop: begin, one poll, end. Returns the
/// word its end replaced.
fn message_activity(words: &Words, turn: u64) -> u64 {
    let began = words.begin(Kind::MessageTurn, Some(tag_of(turn)), since_of(turn));
    assert_eq!(began, turn);
    let poll = words.poll_begin(poll_of(turn));
    words.poll_end(poll);
    words.end()
}

/// The commit races the end swap: a successful commit is returned by that
/// activity's end, and only then.
#[test]
fn the_commit_racing_the_end_swap_is_never_lost() {
    model(|| {
        let words = Arc::new(Words::default());
        let writer = {
            let words = words.clone();
            loom::thread::spawn(move || message_activity(&words, 1))
        };
        let committed = watchdog(&words);
        let ended = writer.join().unwrap();
        assert_eq!(committed.is_some(), kill_committed(ended));
        // The bit is consumed: the closed word carries none.
        assert!(!words.read().unwrap().kill_pending());
        assert!(!kill_committed(words.end()));
    });
}

/// Two consecutive activities and one stale observer: a kill lands on the
/// activity observed, returned by its own end, never by the next one's.
#[test]
fn a_stale_observation_never_kills_the_next_activity() {
    model(|| {
        let words = Arc::new(Words::default());
        let writer = {
            let words = words.clone();
            loom::thread::spawn(move || {
                let first = message_activity(&words, 1);
                let second = words.begin(Kind::Status, None, since_of(2));
                assert_eq!(second, 2);
                (first, words.end())
            })
        };
        let committed = watchdog(&words);
        let (first, second) = writer.join().unwrap();
        match committed {
            Some(1) => assert!(kill_committed(first) && !kill_committed(second)),
            Some(2) => assert!(!kill_committed(first) && kill_committed(second)),
            Some(other) => panic!("committed on turn {other}"),
            None => assert!(!kill_committed(first) && !kill_committed(second)),
        }
    });
}

/// At the saturated maximum turn id two consecutive message activities have
/// the same word, so a stale observation of the first could commit on the
/// second: no commit happens there at all.
#[test]
fn a_saturated_slot_never_takes_a_stale_kill() {
    model(|| {
        let words = Arc::new(Words::default());
        words.word.store(
            word::word(word::MAX_TURN - 1, false, Kind::Idle),
            loom::sync::atomic::Ordering::Relaxed,
        );
        let writer = {
            let words = words.clone();
            loom::thread::spawn(move || {
                let first = message_activity(&words, word::MAX_TURN);
                let second = message_activity(&words, word::MAX_TURN);
                (first, second)
            })
        };
        assert_eq!(watchdog(&words), None);
        let (first, second) = writer.join().unwrap();
        assert!(!kill_committed(first) && !kill_committed(second));
    });
}

/// The runtime drop's swap to DEAD (from an open activity) races the
/// commit: a commit before it is returned by it; none succeeds after it.
#[test]
fn the_drop_swap_consumes_the_bit_and_nothing_commits_after_dead() {
    model(|| {
        let words = Arc::new(Words::default());
        words.begin(Kind::MessageTurn, Some(tag_of(1)), since_of(1));
        let observed = words.read().unwrap();
        let dropper = {
            let words = words.clone();
            loom::thread::spawn(move || words.die())
        };
        let committed = words.commit_kill(observed.word).is_ok();
        let replaced = dropper.join().unwrap();
        assert_eq!(committed, kill_committed(replaced));
        // After D: DEAD, no bit, and a retained observation cannot commit.
        let dead = words.read().unwrap();
        assert!(dead.is_dead() && !dead.kill_pending());
        assert_eq!(
            words.commit_kill(observed.word).unwrap_err().0,
            CommitRefused::Dead
        );
        assert!(!kill_committed(words.die()));
    });
}

/// End, then D, against a watchdog: whichever swap follows a commit
/// returns its bit, the other none; nothing commits on DEAD.
#[test]
fn end_then_death_against_a_commit() {
    model(|| {
        let words = Arc::new(Words::default());
        let writer = {
            let words = words.clone();
            loom::thread::spawn(move || {
                let ended = message_activity(&words, 1);
                (ended, words.die())
            })
        };
        let committed = watchdog(&words);
        let (ended, died) = writer.join().unwrap();
        // The death swap follows a closed word: never a bit.
        assert!(!kill_committed(died));
        assert_eq!(committed.is_some(), kill_committed(ended));
        assert!(words.read().unwrap().is_dead());
    });
}

/// Check one accepted read against the activity its word names.
fn check_read(read: &word::Read) {
    let turn = read.turn();
    let tag_turn = read.tag >> 32;
    let tag_type = read.tag_type() as u64;
    if read.tag != 0 {
        // The tag is the named activity's or an earlier message's, never a
        // later one's (an unpublished activity's tag is retried).
        assert!(tag_turn <= turn, "tag of turn {tag_turn} with word {turn}");
        assert_eq!(tag_type, tag_turn, "tag halves from one store");
    }
    if read.is_open() {
        // An open message activity's own tag, stamp and poll.
        assert_eq!(tag_turn, turn);
        assert_eq!(read.since, since_of(turn));
        let stamp = read.poll & STAMP_MASK;
        assert!(
            read.poll == 0 || stamp == poll_of(turn),
            "poll {stamp} in turn {turn}"
        );
        if read.poll & IN_POLL != 0 {
            assert_eq!(stamp, poll_of(turn));
        }
    }
}

/// A reader racing two consecutive message activities: every accepted read
/// pairs a turn with its own tag, stamp and poll (open), or with the last
/// message's tag (idle).
#[test]
fn accepted_reads_are_never_mixed() {
    model(|| {
        let words = Arc::new(Words::default());
        let writer = {
            let words = words.clone();
            loom::thread::spawn(move || {
                message_activity(&words, 1);
                words.begin(Kind::MessageTurn, Some(tag_of(2)), since_of(2));
                let poll = words.poll_begin(poll_of(2));
                words.poll_end(poll);
            })
        };
        if let Some(read) = words.read() {
            check_read(&read);
        }
        writer.join().unwrap();
        let last = words.read().unwrap();
        check_read(&last);
        assert_eq!(last.turn(), 2);
    });
}

/// The round-three race: activity 2 has stored its tag but not its word,
/// so a reader sees `(1, closed)` twice with activity 2's tag. That read is
/// retried, never accepted.
#[test]
fn an_idle_read_with_the_next_tag_is_retried() {
    model(|| {
        let words = Arc::new(Words::default());
        message_activity(&words, 1);
        let writer = {
            let words = words.clone();
            loom::thread::spawn(move || {
                words.begin(Kind::MessageTurn, Some(tag_of(2)), since_of(2));
            })
        };
        if let Some(read) = words.read() {
            check_read(&read);
            if !read.is_open() {
                assert_eq!(read.turn(), 1);
                assert_eq!(read.tag >> 32, 1, "idle read took turn 2's tag");
            }
        }
        writer.join().unwrap();
    });
}

/// A dead read keeps the last turn and the last message's tag.
#[test]
fn a_dead_read_against_the_last_activity() {
    model(|| {
        let words = Arc::new(Words::default());
        let writer = {
            let words = words.clone();
            loom::thread::spawn(move || {
                message_activity(&words, 1);
                words.die();
            })
        };
        if let Some(read) = words.read() {
            check_read(&read);
            if read.is_dead() {
                assert_eq!(read.turn(), 1);
                assert_eq!(read.tag >> 32, 1);
            }
        }
        writer.join().unwrap();
        assert!(words.read().unwrap().is_dead());
    });
}
