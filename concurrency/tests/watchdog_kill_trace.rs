//! Records the watchdog's fenced kill for TLA+ trace validation against
//! `verification/tla/Introspection.tla` (`TraceIntrospection.tla`, schema
//! `introspection-v1`): the CAS (`Cas`) and the record (`Record`) as two
//! separate steps, the end swaps that consume the bit (`End`, `Panic`,
//! `StartEnd`, `StartPanic`, `HookEnd`, `HookPanic`, `Drop`), the exit
//! decision and D. Each scenario writes `introspection_<name>.json` to
//! `$LIFECYCLE_TRACE_DIR` (default `target/lifecycle-traces`), checked by
//! `trace_check.py`; `negative_checks.py` requires edited copies to be
//! rejected.
//!
//! The watchdog sees every actor of the process: the scenarios run one at a
//! time (`SERIAL`), with one recorded actor each.
#![cfg(all(
    feature = "lifecycle-trace",
    feature = "introspection",
    feature = "async",
    not(spawned_sim)
))]

use spawned_concurrency::{
    introspection::{ReportAction, Watchdog, WatchdogConfig},
    lifecycle_trace,
    message::Message,
    ActorId, ChildHandle, ExitReason, PendingReply,
};
use std::{
    path::PathBuf,
    sync::{mpsc as std_mpsc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(10);
const KILL_AFTER: Duration = Duration::from_millis(30);

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|p| p.into_inner())
}

fn trace_dir() -> PathBuf {
    std::env::var_os("LIFECYCLE_TRACE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target/lifecycle-traces")
        })
}

fn raw(id: ActorId) -> u64 {
    id.to_string().parse().unwrap()
}

/// Stop recording, write the trace, return its events as `Action:x`.
fn write(name: &str, id: ActorId) -> Vec<String> {
    let events = lifecycle_trace::take_introspection(raw(id));
    let json = format!(
        "{{\"name\":\"introspection_{name}\",\"schema\":\"introspection-v1\",\"events\":[\n{}\n]}}\n",
        events.iter().map(|e| e.to_json()).collect::<Vec<_>>().join(",\n")
    );
    let dir = trace_dir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("introspection_{name}.json")), json).unwrap();
    events
        .iter()
        .map(|e| {
            if e.x.is_empty() {
                e.action.to_string()
            } else {
                format!("{}:{}", e.action, e.x)
            }
        })
        .collect()
}

/// `expected` appear in `events` in this order (others may interleave).
fn in_order(events: &[String], expected: &[&str]) {
    let mut at = 0;
    for event in events {
        if at < expected.len() && event == expected[at] {
            at += 1;
        }
    }
    assert_eq!(at, expected.len(), "expected {expected:?} in {events:?}");
}

/// A watchdog config that only kills, at `KILL_AFTER`.
fn killing() -> WatchdogConfig {
    WatchdogConfig::new()
        .long_poll(None)
        .long_turn(None)
        .long_mailbox(None)
        .starvation(None)
        .kill_after(Some(KILL_AFTER))
}

/// Check until the watchdog commits a kill on `id`.
fn kill(id: ActorId) {
    let watchdog = Watchdog::manual(killing());
    let until = Instant::now() + LIMIT;
    loop {
        let reports = watchdog.check_now();
        if let Some(report) = reports.iter().find(|r| r.actor_id == Some(id)) {
            assert_eq!(report.action, ReportAction::KillCommitted, "{report:#?}");
            return;
        }
        assert!(Instant::now() < until, "no kill");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn exit_of(handle: &ChildHandle) -> ExitReason {
    let (tx, rx) = std_mpsc::channel();
    let handle = handle.clone();
    std::thread::spawn(move || {
        let _ = tx.send(handle.wait_exit_blocking());
    });
    rx.recv_timeout(LIMIT).expect("the actor did not exit")
}

struct Gate {
    entered: std_mpsc::Sender<()>,
    release: std_mpsc::Receiver<()>,
}
impl Gate {
    fn new() -> (Self, std_mpsc::Receiver<()>, std_mpsc::Sender<()>) {
        let (entered, entered_rx) = std_mpsc::channel();
        let (release_tx, release) = std_mpsc::channel();
        (Self { entered, release }, entered_rx, release_tx)
    }
    fn pass(&self) {
        self.entered.send(()).unwrap();
        let _ = self.release.recv_timeout(LIMIT);
    }
}

/// Wedge a turn on the gate, then panic or not.
struct Wedge(Gate, bool);
impl Message for Wedge {
    type Result = ();
}

mod tasks_mode {
    use super::*;
    use spawned_concurrency::tasks::{Actor, ActorStart, Backend, Context, Handler};

    #[derive(Default)]
    struct Worker {
        started: Option<Gate>,
        stopped: Option<Gate>,
        panic_in_started: bool,
        panic_in_stopped: bool,
    }
    impl Actor for Worker {
        async fn started(&mut self, _: &Context<Self>) {
            if let Some(gate) = &self.started {
                gate.pass();
            }
            if self.panic_in_started {
                panic!("started boom");
            }
        }
        async fn stopped(&mut self, _: &Context<Self>) {
            if let Some(gate) = &self.stopped {
                gate.pass();
            }
            if self.panic_in_stopped {
                panic!("stopped boom");
            }
        }
    }
    impl Handler<Wedge> for Worker {
        async fn handle(&mut self, msg: Wedge, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            msg.0.pass();
            if msg.1 {
                panic!("handler boom");
            }
            reply.reply(());
        }
    }
    struct Forever;
    impl Message for Forever {
        type Result = ();
    }
    impl Handler<Forever> for Worker {
        async fn handle(&mut self, _: Forever, _: PendingReply<'_, ()>, _: &Context<Self>) {
            std::future::pending::<()>().await;
        }
    }

    fn spawn(worker: Worker) -> spawned_concurrency::tasks::ActorRef<Worker> {
        lifecycle_trace::record_introspection();
        worker.with_options(Backend::Thread).spawn().unwrap()
    }

    /// A wedged turn, then its return or a panic: the end swap consumes the
    /// bit, exit skips `stopped()`, D is `Killed`.
    #[test]
    fn wedged_turn_with_a_fenced_kill() {
        let _serial = serial();
        let rt = spawned_rt::tasks::Runtime::new().unwrap();
        let _guard = rt.enter();
        for panic in [false, true] {
            let actor = spawn(Worker::default());
            let (gate, entered, release) = Gate::new();
            actor.send(Wedge(gate, panic)).unwrap();
            entered.recv_timeout(LIMIT).unwrap();
            kill(actor.id());
            release.send(()).unwrap();
            assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
            let name = if panic {
                "fenced_kill_then_handler_panic"
            } else {
                "fenced_kill_of_a_wedged_turn"
            };
            let events = write(name, actor.id());
            let end = if panic { "Panic:turn" } else { "End:msg" };
            in_order(
                &events,
                &[
                    "Dispatch:msg",
                    "Cas:ok",
                    "Record",
                    end,
                    "Exit:skip",
                    "Die:Killed",
                ],
            );
        }
    }

    /// A kill during `started()` (returning or panicking): exit begins
    /// without `stopped()`.
    #[test]
    fn fenced_kill_during_started() {
        let _serial = serial();
        let rt = spawned_rt::tasks::Runtime::new().unwrap();
        let _guard = rt.enter();
        for panic in [false, true] {
            let (gate, entered, release) = Gate::new();
            let actor = spawn(Worker {
                started: Some(gate),
                panic_in_started: panic,
                ..Worker::default()
            });
            entered.recv_timeout(LIMIT).unwrap();
            kill(actor.id());
            release.send(()).unwrap();
            assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
            let (name, end): (_, &[&str]) = if panic {
                ("fenced_kill_then_panic_in_started", &["StartPanic"])
            } else {
                ("fenced_kill_during_started", &["StartEnd", "Exit:skip"])
            };
            let events = write(name, actor.id());
            let mut expected = vec!["Cas:ok", "Record"];
            expected.extend_from_slice(end);
            expected.push("Die:Killed");
            in_order(&events, &expected);
            assert!(!events.iter().any(|e| e == "HookBegin"));
        }
    }

    /// A kill during `stopped()` (returning or panicking): the hook
    /// finishes, the reason is `Killed`.
    #[test]
    fn fenced_kill_during_stopped() {
        let _serial = serial();
        let rt = spawned_rt::tasks::Runtime::new().unwrap();
        let _guard = rt.enter();
        for panic in [false, true] {
            let (gate, entered, release) = Gate::new();
            let actor = spawn(Worker {
                stopped: Some(gate),
                panic_in_stopped: panic,
                ..Worker::default()
            });
            actor.child_handle().stop();
            entered.recv_timeout(LIMIT).unwrap();
            kill(actor.id());
            release.send(()).unwrap();
            assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
            let (name, end) = if panic {
                ("fenced_kill_then_panic_in_stopped", "HookPanic")
            } else {
                ("fenced_kill_during_stopped", "HookEnd")
            };
            let events = write(name, actor.id());
            in_order(
                &events,
                &[
                    "Exit:run",
                    "HookBegin",
                    "Cas:ok",
                    "Record",
                    end,
                    "Die:Killed",
                ],
            );
        }
    }

    /// The end swap wins the race: the watchdog observed the open turn,
    /// is delayed before its CAS (failpoint `watchdog.before_cas`), the
    /// turn ends meanwhile, and the CAS fails on the closed word. Nothing
    /// is killed; the actor stops normally later.
    #[cfg(feature = "failpoints")]
    #[test]
    fn the_end_swap_wins_the_race() {
        use spawned_concurrency::failpoints::{self, Action, FailPoint, FailScenario};
        let _serial = serial();
        let _scenario = FailScenario::setup();
        // Error: the watchdog waits until the observed turn has ended
        // before its CAS (a handshake, not a timed delay).
        failpoints::configure(
            "watchdog.before_cas",
            FailPoint::new(Action::Error).times(1),
        )
        .unwrap();
        let rt = spawned_rt::tasks::Runtime::new().unwrap();
        let _guard = rt.enter();
        let actor = spawn(Worker::default());
        let (gate, entered, release) = Gate::new();
        actor.send(Wedge(gate, false)).unwrap();
        entered.recv_timeout(LIMIT).unwrap();
        let id = actor.id();
        let (report_tx, report) = std_mpsc::channel();
        std::thread::spawn(move || {
            let watchdog = Watchdog::manual(killing());
            let until = Instant::now() + LIMIT;
            loop {
                let reports = watchdog.check_now();
                if let Some(r) = reports.iter().find(|r| r.actor_id == Some(id)) {
                    let _ = report_tx.send(r.action);
                    return;
                }
                if Instant::now() > until {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        // The watchdog holds its CAS until the word moves: let the turn end.
        let until = Instant::now() + LIMIT;
        while failpoints::stats("watchdog.before_cas").fired == 0 {
            assert!(Instant::now() < until, "the CAS was never reached");
            std::thread::sleep(Duration::from_millis(1));
        }
        release.send(()).unwrap();
        assert_eq!(
            report.recv_timeout(LIMIT).unwrap(),
            ReportAction::KillSkipped
        );
        actor.child_handle().stop();
        assert_eq!(exit_of(&actor.child_handle()), ExitReason::Normal);
        let events = write("fenced_kill_loses_to_the_end_swap", actor.id());
        in_order(
            &events,
            &[
                "Dispatch:msg",
                "Observe",
                "End:msg",
                "Cas:fail",
                "Exit:run",
                "Die:Shutdown",
            ],
        );
        assert!(!events.iter().any(|e| e == "Record"));
    }

    /// The model has one watchdog: the first watchdog to sample a traced
    /// actor claims its log, and a second one's events are recorded as
    /// `other` (which `TraceIntrospection.tla` rejects). The trace is not
    /// written: it is outside the model by construction.
    #[test]
    fn a_second_watchdog_is_marked_outside_the_model() {
        let _serial = serial();
        let rt = spawned_rt::tasks::Runtime::new().unwrap();
        let _guard = rt.enter();
        let actor = spawn(Worker::default());
        let (gate, entered, release) = Gate::new();
        actor.send(Wedge(gate, false)).unwrap();
        entered.recv_timeout(LIMIT).unwrap();
        let first = Watchdog::manual(killing());
        let second = Watchdog::manual(killing());
        first.check_now();
        second.check_now();
        first.check_now();
        release.send(()).unwrap();
        actor.child_handle().stop();
        assert_eq!(exit_of(&actor.child_handle()), ExitReason::Normal);
        let events: Vec<String> = lifecycle_trace::take_introspection(raw(actor.id()))
            .iter()
            .map(|e| format!("{}:{}", e.action, e.x))
            .collect();
        in_order(&events, &["Observe:", "Observe:other", "Observe:"]);
    }

    /// The runtime drops an actor whose killed turn never returns: the drop
    /// swap, then D (`Killed`).
    #[test]
    fn fenced_kill_then_runtime_drop() {
        let _serial = serial();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let actor = runtime.block_on(async {
            lifecycle_trace::record_introspection();
            let actor = Worker::default().spawn();
            actor.send(Forever).unwrap();
            for _ in 0..1000 {
                if actor.info().activity.value().is_some_and(|a| {
                    a.turn.0 >= 2
                        && a.kind != spawned_concurrency::introspection::ActivityKind::Idle
                }) {
                    break;
                }
                spawned_rt::tasks::yield_now().await;
            }
            actor
        });
        kill(actor.id());
        let handle = actor.child_handle();
        let id = actor.id();
        drop(actor);
        drop(runtime);
        assert_eq!(exit_of(&handle), ExitReason::Killed);
        let events = write("fenced_kill_then_runtime_drop", id);
        in_order(
            &events,
            &["Dispatch:msg", "Cas:ok", "Record", "Drop", "Die:Killed"],
        );
    }
}

mod threads_mode {
    use super::*;
    use spawned_concurrency::threads::{Actor, ActorStart, Context, Handler};

    struct Worker;
    impl Actor for Worker {}
    impl Handler<Wedge> for Worker {
        fn handle(&mut self, msg: Wedge, reply: PendingReply<'_, ()>, _: &Context<Self>) {
            msg.0.pass();
            if msg.1 {
                panic!("handler boom");
            }
            reply.reply(());
        }
    }

    #[test]
    fn native_wedged_turn_with_a_fenced_kill() {
        let _serial = serial();
        lifecycle_trace::record_introspection();
        let actor = Worker.spawn();
        let (gate, entered, release) = Gate::new();
        actor.send(Wedge(gate, false)).unwrap();
        entered.recv_timeout(LIMIT).unwrap();
        kill(actor.id());
        release.send(()).unwrap();
        assert_eq!(exit_of(&actor.child_handle()), ExitReason::Killed);
        let events = write("native_fenced_kill_of_a_wedged_turn", actor.id());
        in_order(
            &events,
            &[
                "Dispatch:msg",
                "Cas:ok",
                "Record",
                "End:msg",
                "Exit:skip",
                "Die:Killed",
            ],
        );
    }
}
