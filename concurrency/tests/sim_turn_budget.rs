//! Simulator turn budget (ROADMAP rank 8b): a run fails when one actor turn
//! runs longer than `SPAWNED_SIM_TURN_BUDGET` inside a single poll, naming
//! the actor and the message type, and the same run replayed goes over the
//! budget again (determinism D10: a one-off pause of a loaded machine does
//! not fail a run). Run with:
//!
//! ```sh
//! RUSTFLAGS="--cfg spawned_sim --cfg tokio_unstable" cargo test -p spawned-concurrency --test sim_turn_budget
//! ```
#![cfg(all(spawned_sim, feature = "async"))]

use spawned_concurrency::{
    message::Message,
    tasks::{Actor, ActorStart, Context, Handler},
};
use spawned_rt::tasks::{sim, SimTest};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// Budget used by the in-process tests; the blocking sections run well past
/// it and the yielding ones stay well under it.
const BUDGET: Duration = Duration::from_millis(200);
const OVER: Duration = Duration::from_millis(500);

struct Worker;
impl Actor for Worker {}

/// Blocks the thread (`std::thread::sleep`) for `OVER`.
struct Nap;
impl Message for Nap {
    type Result = ();
}
impl Handler<Nap> for Worker {
    async fn handle(
        &mut self,
        _msg: Nap,
        __reply: spawned_concurrency::PendingReply<'_, ()>,
        _ctx: &Context<Self>,
    ) {
        let __value: () = async {
            std::thread::sleep(OVER);
        }
        .await;
        __reply.reply(__value);
    }
}

/// Spins on the CPU for `OVER` with no await point.
struct Spin;
impl Message for Spin {
    type Result = u64;
}
impl Handler<Spin> for Worker {
    async fn handle(
        &mut self,
        _msg: Spin,
        __reply: spawned_concurrency::PendingReply<'_, u64>,
        _ctx: &Context<Self>,
    ) {
        let __value: u64 = async {
            // The real clock: `std::time::Instant` is virtual inside a
            // simulated poll and does not move while a handler spins.
            let start = spawned_rt::tasks::sim::wall_now();
            let mut n = 0u64;
            while spawned_rt::tasks::sim::wall_now() - start < OVER {
                n = std::hint::black_box(n.wrapping_add(1));
            }
            n
        }
        .await;
        __reply.reply(__value);
    }
}

/// The same total work as `Nap`, in short stretches separated by awaits, plus
/// a long virtual sleep.
struct Chunked;
impl Message for Chunked {
    type Result = ();
}
impl Handler<Chunked> for Worker {
    async fn handle(
        &mut self,
        _msg: Chunked,
        __reply: spawned_concurrency::PendingReply<'_, ()>,
        _ctx: &Context<Self>,
    ) {
        let __value: () = async {
            for _ in 0..25 {
                std::thread::sleep(Duration::from_millis(20));
                sim::yield_now().await;
            }
            sim::sleep(Duration::from_secs(1)).await;
        }
        .await;
        __reply.reply(__value);
    }
}

/// Blocks for `OVER` only the first time any run in this process handles it,
/// as a machine that stalls once would; a replay of the run is clean. Counts
/// its executions, so a test can see that the run was replayed.
struct NapOnce;
impl Message for NapOnce {
    type Result = ();
}
static NAP_ONCE_RUNS: AtomicUsize = AtomicUsize::new(0);
impl Handler<NapOnce> for Worker {
    async fn handle(
        &mut self,
        _msg: NapOnce,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _ctx: &Context<Self>,
    ) {
        if NAP_ONCE_RUNS.fetch_add(1, Ordering::SeqCst) == 0 {
            std::thread::sleep(OVER);
        }
        reply.reply(());
    }
}

/// `NapOnce` for `once_child`, with its own counter, so running the ignored
/// child in the same process (`--include-ignored`) does not disturb
/// `overrun_that_the_replay_does_not_repeat_passes`.
struct ChildNapOnce;
impl Message for ChildNapOnce {
    type Result = ();
}
static CHILD_NAP_ONCE_RUNS: AtomicUsize = AtomicUsize::new(0);
impl Handler<ChildNapOnce> for Worker {
    async fn handle(
        &mut self,
        _msg: ChildNapOnce,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _ctx: &Context<Self>,
    ) {
        if CHILD_NAP_ONCE_RUNS.fetch_add(1, Ordering::SeqCst) == 0 {
            std::thread::sleep(OVER);
        }
        reply.reply(());
    }
}

/// `NapOnce` for `cleanup_panic_after_an_overrun_is_not_confirmed_away`.
struct CleanupNapOnce;
impl Message for CleanupNapOnce {
    type Result = ();
}
static CLEANUP_NAP_ONCE_RUNS: AtomicUsize = AtomicUsize::new(0);
impl Handler<CleanupNapOnce> for Worker {
    async fn handle(
        &mut self,
        _msg: CleanupNapOnce,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _ctx: &Context<Self>,
    ) {
        if CLEANUP_NAP_ONCE_RUNS.fetch_add(1, Ordering::SeqCst) == 0 {
            std::thread::sleep(OVER);
        }
        reply.reply(());
    }
}

/// `Nap`, counting its executions, for `shrink_counts_confirmations`.
struct CountedNap;
impl Message for CountedNap {
    type Result = ();
}
static COUNTED_NAPS: AtomicUsize = AtomicUsize::new(0);
impl Handler<CountedNap> for Worker {
    async fn handle(
        &mut self,
        _msg: CountedNap,
        reply: spawned_concurrency::PendingReply<'_, ()>,
        _ctx: &Context<Self>,
    ) {
        COUNTED_NAPS.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(OVER);
        reply.reply(());
    }
}

#[derive(Clone, Copy)]
enum Work {
    Nap,
    Spin,
    Chunked,
    NapOnce,
}

/// One simulated run: start a worker, send it `work` as a request, return the
/// run's failure, if any.
fn run(budget: Option<Duration>, work: Work) -> Option<String> {
    let body = move |_seed| async move {
        sim::set_turn_budget(budget);
        let worker = Worker.spawn();
        match work {
            Work::Nap => worker.request(Nap).await.unwrap(),
            Work::Spin => {
                worker.request(Spin).await.unwrap();
            }
            Work::Chunked => worker.request(Chunked).await.unwrap(),
            Work::NapOnce => worker.request(NapOnce).await.unwrap(),
        }
    };
    // Independent of a developer's SPAWNED_SIM_TURN_BUDGET_CONFIRM: these
    // tests assert on confirmation.
    sim::set_turn_budget_confirm(Some(true));
    sim::run_once(1, None, &body).failure
}

fn assert_names(failure: &str, message: &str) {
    assert!(failure.contains("turn over budget"), "{failure}");
    assert!(
        failure.contains("actor `sim_turn_budget::Worker`"),
        "the failure names the actor: {failure}"
    );
    assert!(
        failure.contains(&format!("handling `sim_turn_budget::{message}`")),
        "the failure names the message type: {failure}"
    );
    assert!(failure.contains("more than 200 ms"), "{failure}");
    assert!(
        failure.contains("confirmed: the replay of the same run went over the budget too"),
        "a blocking turn overruns on the replay too: {failure}"
    );
}

#[test]
fn blocking_handler_fails_naming_actor_and_message() {
    let failure = run(Some(BUDGET), Work::Nap).expect("a blocking turn must fail the run");
    assert_names(&failure, "Nap");
}

#[test]
fn spinning_handler_fails_naming_actor_and_message() {
    let failure = run(Some(BUDGET), Work::Spin).expect("a spinning turn must fail the run");
    assert_names(&failure, "Spin");
}

/// The budget is per stretch between awaits, not per turn: a handler that
/// does the same total work in short stretches passes, and virtual sleeps
/// cost no wall-clock time.
#[test]
fn handler_that_awaits_passes() {
    assert_eq!(run(Some(BUDGET), Work::Chunked), None);
}

/// D10: an overrun the replay of the same run does not repeat (here a sleep
/// on the first execution only) is machine load, not a blocking handler.
#[test]
fn overrun_that_the_replay_does_not_repeat_passes() {
    assert_eq!(run(Some(BUDGET), Work::NapOnce), None);
    assert_eq!(
        NAP_ONCE_RUNS.load(Ordering::SeqCst),
        2,
        "the overrun was detected and the run replayed once"
    );
}

/// D10 confirms only a run that failed with nothing but the overrun: a
/// panic while cleaning up the stopped run is reported, not replayed away by
/// a clean replay. (A task's destructor panic is contained, as in Tokio; a
/// timer's waker is dropped by the cleanup itself.)
#[test]
fn cleanup_panic_after_an_overrun_is_not_confirmed_away() {
    use std::future::Future;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::task::{Wake, Waker};
    /// Panics when dropped while the body is between its two steps.
    static ARMED: AtomicBool = AtomicBool::new(false);
    struct Armed;
    impl Wake for Armed {
        fn wake(self: Arc<Self>) {
            panic!("the 10 s timer must not fire");
        }
    }
    impl Drop for Armed {
        fn drop(&mut self) {
            if ARMED.load(Ordering::SeqCst) {
                panic!("waker dropped mid-run");
            }
        }
    }
    let body = |_seed| async {
        sim::set_turn_budget(Some(BUDGET));
        ARMED.store(true, Ordering::SeqCst);
        // A timer that holds the waker until the run's cleanup drops it
        // (leaked, so the body's own unwinding cannot drop it first).
        let mut sleep = Box::pin(sim::sleep(Duration::from_secs(10)));
        let waker = Waker::from(Arc::new(Armed));
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(sleep.as_mut().poll(&mut cx).is_pending());
        std::mem::forget(sleep);
        drop(waker);
        Worker.spawn().request(CleanupNapOnce).await.unwrap();
        ARMED.store(false, Ordering::SeqCst);
    };
    sim::set_turn_budget_confirm(Some(true));
    let failure = sim::run_once(1, None, &body).failure;
    ARMED.store(false, Ordering::SeqCst);
    let failure = failure.expect("the cleanup panic must fail the run");
    assert!(
        failure.contains("cleanup panicked: waker dropped mid-run")
            && failure.contains("turn over budget"),
        "{failure}"
    );
    assert_eq!(
        CLEANUP_NAP_ONCE_RUNS.load(Ordering::SeqCst),
        1,
        "the run is not replayed"
    );
}

/// Codex P2 (#352): a first run that overruns cleanly, confirmed by a replay
/// that overruns too and then panics while cleaning up, fails with the
/// cleanup panic, saying the overrun was confirmed, not that the replay
/// stayed within the budget.
#[test]
fn cleanup_panic_in_the_confirming_replay_fails_as_confirmed() {
    use std::future::Future;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::task::{Wake, Waker};
    /// Armed in the second execution of the body (the replay) only.
    static ARMED: AtomicBool = AtomicBool::new(false);
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    struct Armed;
    impl Wake for Armed {
        fn wake(self: Arc<Self>) {
            panic!("the 10 s timer must not fire");
        }
    }
    impl Drop for Armed {
        fn drop(&mut self) {
            if ARMED.load(Ordering::SeqCst) {
                panic!("waker dropped mid-replay");
            }
        }
    }
    let body = |_seed| async {
        sim::set_turn_budget(Some(BUDGET));
        let replay = RUNS.fetch_add(1, Ordering::SeqCst) == 1;
        ARMED.store(replay, Ordering::SeqCst);
        let mut sleep = Box::pin(sim::sleep(Duration::from_secs(10)));
        let waker = Waker::from(Arc::new(Armed));
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(sleep.as_mut().poll(&mut cx).is_pending());
        std::mem::forget(sleep);
        drop(waker);
        Worker.spawn().request(Nap).await.unwrap();
        ARMED.store(false, Ordering::SeqCst);
    };
    sim::set_turn_budget_confirm(Some(true));
    let failure = sim::run_once(1, None, &body).failure;
    ARMED.store(false, Ordering::SeqCst);
    let failure = failure.expect("the cleanup panic must fail the run");
    assert_eq!(RUNS.load(Ordering::SeqCst), 2, "the run is replayed once");
    assert!(
        failure.contains("cleanup panicked: waker dropped mid-replay")
            && failure.contains("turn over budget")
            && failure.contains("confirmed: the replay of the same run went over the budget too")
            && failure.contains("for inspection"),
        "{failure}"
    );
}

/// The shrinker's budget counts the replays that confirm an overrun: with a
/// budget of 3 a candidate and its strict check could otherwise spend 4.
#[test]
fn shrink_counts_confirmations() {
    let body = |_seed| async {
        sim::set_turn_budget(Some(BUDGET));
        Worker.spawn().request(CountedNap).await.unwrap();
    };
    sim::set_turn_budget_confirm(Some(true));
    let outcome = sim::run_once(1, None, &body);
    let failure = outcome.failure.expect("a blocking turn must fail the run");
    assert_eq!(
        COUNTED_NAPS.load(Ordering::SeqCst),
        2,
        "confirmed by a replay"
    );
    // One deviation, so the shrinker has a candidate to try.
    let mut tape = outcome.tape;
    tape.decisions = vec![sim::Decision::Poll(0)];
    for budget in [3, 4] {
        let before = COUNTED_NAPS.load(Ordering::SeqCst);
        let (_, runs) = sim::shrink(&tape, &failure, &body, budget);
        let spent = COUNTED_NAPS.load(Ordering::SeqCst) - before;
        assert_eq!(spent, runs, "every run is charged");
        assert!(runs <= budget, "{runs} runs for a budget of {budget}");
    }
}

#[test]
fn disabled_budget_lets_a_blocking_handler_pass() {
    assert_eq!(run(None, Work::Nap), None);
}

/// Run by `env_var_tunes_and_disables_the_check` in a child process.
#[test]
#[ignore = "run in a child process by env_var_tunes_and_disables_the_check"]
fn blocking_child() {
    SimTest::new()
        .named(env!("CARGO_PKG_NAME"), module_path!(), "blocking_child")
        .seeds(0..1)
        .run(|_seed| async {
            Worker.spawn().request(Nap).await.unwrap();
        });
}

/// Run by `confirmation_warns_and_can_be_disabled` in a child process: the
/// handler overruns on the process's first run only.
#[test]
#[ignore = "run in a child process by confirmation_warns_and_can_be_disabled"]
fn once_child() {
    SimTest::new()
        .named(env!("CARGO_PKG_NAME"), module_path!(), "once_child")
        .seeds(0..1)
        .run(|_seed| async {
            Worker.spawn().request(ChildNapOnce).await.unwrap();
        });
}

/// D10 end to end, through `SimTest`: a one-off overrun passes with a
/// warning naming the seed and the first run's failure and tape;
/// `SPAWNED_SIM_TURN_BUDGET_CONFIRM=0` fails it on the first overrun.
#[test]
fn confirmation_warns_and_can_be_disabled() {
    let tapes = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("sim-turn-confirm");
    let run_child = |confirm: Option<&str>, tape_dir: bool, tape: Option<&str>| {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["once_child", "--exact", "--ignored", "--nocapture"])
            .env("SPAWNED_SIM_SHRINK", "0")
            .env_remove("SPAWNED_SIM_TURN_BUDGET")
            .env_remove("SPAWNED_SIM_SEED")
            .env_remove("SPAWNED_SIM_STRATEGY");
        match tape {
            Some(tape) => command.env("SPAWNED_SIM_TAPE", tape),
            None => command.env_remove("SPAWNED_SIM_TAPE"),
        };
        if tape_dir {
            command.env("SPAWNED_SIM_TAPE_DIR", &tapes);
        } else {
            command.env_remove("SPAWNED_SIM_TAPE_DIR");
        }
        match confirm {
            Some(confirm) => command.env("SPAWNED_SIM_TURN_BUDGET_CONFIRM", confirm),
            None => command.env_remove("SPAWNED_SIM_TURN_BUDGET_CONFIRM"),
        };
        let output = command.output().expect("cannot run the test binary");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let child = |confirm: Option<&str>, tape_dir: bool| run_child(confirm, tape_dir, None);
    let child_with_tape = |tape: &str| run_child(None, false, Some(tape));

    let (passed, stderr) = child(None, true);
    assert!(passed, "a one-off overrun must pass:\n{stderr}");
    assert!(
        stderr.contains("stayed within it") && stderr.contains("seed 0"),
        "{stderr}"
    );
    assert!(
        stderr.contains("handling `sim_turn_budget::ChildNapOnce`"),
        "the warning names the first failure: {stderr}"
    );
    // The tapes go to files, not to stderr.
    assert!(!stderr.contains("# spawned-sim tape v2"), "{stderr}");
    assert!(
        stderr.contains("the first run stopped after")
            && stderr.contains("its tape (for inspection): "),
        "{stderr}"
    );
    let line = stderr
        .lines()
        .find(|l| l.contains("replay tape: SPAWNED_SIM_TAPE="))
        .unwrap_or_else(|| panic!("no replay line: {stderr}"));
    let path = line
        .split("SPAWNED_SIM_TAPE=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap();
    let tape = std::fs::read_to_string(path).expect("the replay's tape was written");
    assert!(tape.starts_with("# spawned-sim tape v2"), "{tape}");
    // The replay line points at the completed replay's tape, which replays
    // strictly (the first run's, cut short by the overrun, would diverge).
    let (passed, stderr) = child_with_tape(path);
    assert!(passed, "the replay line must replay:\n{stderr}");
    assert!(!stderr.contains("replay diverged"), "{stderr}");

    // Without a tape directory, only its length and how to reproduce it.
    let (passed, stderr) = child(None, false);
    assert!(passed, "{stderr}");
    assert!(
        stderr.contains("the first run stopped after")
            && stderr.contains("set SPAWNED_SIM_TAPE_DIR to keep the tapes")
            && stderr.contains("SPAWNED_SIM_SEED=0"),
        "{stderr}"
    );

    let (passed, stderr) = child(Some("0"), true);
    assert!(
        !passed,
        "SPAWNED_SIM_TURN_BUDGET_CONFIRM=0 must fail on the first overrun:\n{stderr}"
    );
    assert!(!stderr.contains("stayed within it"), "{stderr}");
}

/// `SPAWNED_SIM_TURN_BUDGET` end to end, through `SimTest`: the default
/// budget fails a 500 ms blocking turn and the report carries the seed and
/// tape replay lines; a larger budget or 0 lets it pass.
#[test]
fn env_var_tunes_and_disables_the_check() {
    let tapes = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("sim-turn-budget");
    let child = |budget: Option<&str>| {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["blocking_child", "--exact", "--ignored", "--nocapture"])
            .env("SPAWNED_SIM_SHRINK", "0")
            .env("SPAWNED_SIM_TAPE_DIR", &tapes)
            .env_remove("SPAWNED_SIM_TURN_BUDGET_CONFIRM")
            .env_remove("SPAWNED_SIM_SEED")
            .env_remove("SPAWNED_SIM_TAPE")
            .env_remove("SPAWNED_SIM_STRATEGY");
        match budget {
            Some(budget) => command.env("SPAWNED_SIM_TURN_BUDGET", budget),
            None => command.env_remove("SPAWNED_SIM_TURN_BUDGET"),
        };
        let output = command.output().expect("cannot run the test binary");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };

    let (passed, stderr) = child(None);
    assert!(!passed, "the default budget must fail the run:\n{stderr}");
    assert!(
        stderr.contains("actor `sim_turn_budget::Worker` handling `sim_turn_budget::Nap`"),
        "{stderr}"
    );
    assert!(stderr.contains("more than 250 ms"), "{stderr}");
    assert!(
        stderr.contains("replay seed:") && stderr.contains("SPAWNED_SIM_SEED=0"),
        "{stderr}"
    );
    assert!(stderr.contains("replay tape:"), "{stderr}");

    let (passed, stderr) = child(Some("0"));
    assert!(
        passed,
        "SPAWNED_SIM_TURN_BUDGET=0 must disable the check:\n{stderr}"
    );
    let (passed, stderr) = child(Some("5000"));
    assert!(
        passed,
        "a 5 s budget must let a 500 ms turn pass:\n{stderr}"
    );
}
