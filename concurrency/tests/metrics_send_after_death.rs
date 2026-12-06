#![cfg(feature = "async")]
#![cfg(feature = "metrics")]
//! How a send that races its target's death is counted (`spawned_messages_rejected_total`
//! vs `spawned_messages_discarded_total`), pinned because client qualification judges the
//! rejected count. A send admitted before the death point and dropped there is discarded;
//! a send after it is refused with `NoProc` and rejected. A failed start (`Init::stop`) and
//! a stop from a handler count the same way, as they did in 0.8.0 (where a failed start was
//! `ctx.stop()` inside `started()`). One test per process: the counters are process-wide.
use spawned_concurrency::{
    metrics,
    tasks::{Actor, ActorStart, Context, Handler, Init},
    ActorError, ExitReason,
};
use tokio::sync::oneshot;

struct Ping;
impl spawned_concurrency::message::Message for Ping {
    type Result = ();
}

/// A connection-like actor: its start may fail after a gate (a handshake), and its first
/// message stops it (a disconnect).
struct Conn {
    entered: Option<oneshot::Sender<()>>,
    gate: Option<oneshot::Receiver<()>>,
    fail: bool,
}
impl Actor for Conn {
    async fn started(&mut self, _: &Context<Self>) -> Init<Self> {
        if let Some(entered) = self.entered.take() {
            let _ = entered.send(());
        }
        if let Some(gate) = self.gate.take() {
            let _ = gate.await;
        }
        if self.fail {
            Init::stop(ExitReason::Normal)
        } else {
            Init::ready()
        }
    }
}
impl Handler<Ping> for Conn {
    async fn handle(
        &mut self,
        _: Ping,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        ctx: &Context<Self>,
    ) {
        reply.reply(());
        ctx.stop();
    }
}

/// (rejected, discarded) so far.
fn counts() -> (u64, u64) {
    let s = metrics::snapshot();
    (s.messages_rejected_total, s.messages_discarded_total)
}

fn delta(before: (u64, u64)) -> (u64, u64) {
    let now = counts();
    (now.0 - before.0, now.1 - before.1)
}

#[test]
fn sends_racing_a_death_are_discarded_before_the_death_point_and_rejected_after() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            // Failed start: a send while started() is suspended (a handshake in flight) is
            // admitted, then discarded.
            let (entered_tx, entered) = oneshot::channel();
            let (release, gate) = oneshot::channel();
            let failed = Conn {
                entered: Some(entered_tx),
                gate: Some(gate),
                fail: true,
            }
            .spawn();
            entered.await.unwrap();
            let before = counts();
            failed.send(Ping).unwrap();
            release.send(()).unwrap();
            failed.join().await;
            assert_eq!(delta(before), (0, 1), "send during a failed start");
            // ... and a send after its death is refused and rejected.
            let before = counts();
            assert!(matches!(failed.send(Ping), Err(ActorError::NoProc)));
            assert_eq!(delta(before), (1, 0), "send after a failed start");

            // Handler stop: a message queued behind the stop is discarded ...
            let stopped = Conn {
                entered: None,
                gate: None,
                fail: false,
            }
            .spawn();
            let before = counts();
            stopped.send(Ping).unwrap();
            stopped.send(Ping).unwrap();
            stopped.join().await;
            assert_eq!(delta(before), (0, 1), "send queued behind a stop");
            // ... and a send after the death is rejected.
            let before = counts();
            assert!(matches!(stopped.send(Ping), Err(ActorError::NoProc)));
            assert_eq!(delta(before), (1, 0), "send after a stop");
        });
}
