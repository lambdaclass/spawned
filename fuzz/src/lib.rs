//! Coverage-guided scenario fuzzing of spawned on the deterministic simulator.
//!
//! A fuzz input decodes (via `arbitrary`) to a [`Scenario`]: a simulator seed,
//! a scheduling strategy and a sequence of operations over actors, links,
//! monitors, timers, supervisors and actor systems. [`run_body`] interprets it
//! inside one simulated world and checks the semantics contract
//! (`docs/design/semantics.md`) as it goes; [`fuzz_one`] runs it under the
//! chosen strategy and aborts with the failure, its decision tape and a replay
//! command when an oracle is violated. See `docs/TESTING.md` ("Scenario
//! fuzzing") for the workflow.
//!
//! Only compiles under `--cfg spawned_sim --cfg tokio_unstable`.

#[cfg(not(spawned_sim))]
compile_error!(
    "spawned-fuzz runs on the simulator: build with \
     RUSTFLAGS=\"--cfg spawned_sim --cfg tokio_unstable\""
);

mod driver;
mod evidence;
mod fault;
mod oracles;
pub mod scenario;
mod world;

pub use driver::{run_body, run_body_reporting, Report};
pub use scenario::*;
pub use world::Sites;

use spawned_rt::tasks::sim::{
    self,
    explore::{explore, Strategy},
    Tape,
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

/// The strategy a [`Sched`] stands for (one run).
pub fn strategy(sched: Sched) -> Strategy {
    match sched {
        Sched::Random => Strategy::Random,
        Sched::Pct { depth, steps } => Strategy::Pct {
            depth: 1 + (depth % 4) as u32,
            steps: Some(1 + (steps % 4000) as u64),
            fair_after: None,
        },
        Sched::Canonical => Strategy::Dfs {
            bound: 0,
            depth: None,
            fair_after: None,
        },
    }
}

/// Result of one scenario execution.
#[derive(Debug, Clone)]
pub struct Run {
    pub failure: Option<String>,
    /// Decision tape of the run (always for random runs and failures).
    pub tape: Option<Tape>,
    pub polls: u64,
    /// Violation details (kind: detail) of a failing run.
    pub details: Vec<String>,
    /// Injection-site statistics of the run.
    pub sites: Sites,
}

/// Run `scenario` once under its own seed and strategy, or strictly replay
/// `tape` instead.
pub fn execute(scenario: &Scenario, tape: Option<&Tape>) -> Run {
    init();
    let report = Arc::new(Mutex::new(Report::default()));
    let body = |seed: u64| run_body_reporting(scenario.clone(), seed, Some(report.clone()));
    let (failure, polls, tape) = if let Some(tape) = tape {
        let outcome = sim::run_once(tape.seed, Some(tape), &body);
        (outcome.failure, outcome.stats.steps, Some(outcome.tape))
    } else {
        match scenario.sched {
            Sched::Random => {
                let outcome = sim::run_once(scenario.seed, None, &body);
                (outcome.failure, outcome.stats.steps, Some(outcome.tape))
            }
            sched => {
                // One run: the report is that run's.
                let report = explore(&strategy(sched), scenario.seed, 1, &body);
                match report.found {
                    Some(found) => (
                        found.outcome.failure,
                        found.outcome.stats.steps,
                        Some(found.outcome.tape),
                    ),
                    None => (None, report.max_polls, None),
                }
            }
        }
    };
    let Report { details, sites } =
        std::mem::take(&mut *report.lock().unwrap_or_else(|p| p.into_inner()));
    Run {
        failure,
        tape,
        polls,
        details,
        sites,
    }
}

/// The fuzz target: run, and on failure print the scenario, save the tape
/// and abort (libFuzzer then saves the input as a crash).
pub fn fuzz_one(scenario: &Scenario) {
    let run = execute(scenario, None);
    let Some(failure) = run.failure else {
        return;
    };
    eprintln!("spawned-fuzz: FAILED: {failure}");
    for detail in &run.details {
        eprintln!("spawned-fuzz:   {detail}");
    }
    eprintln!(
        "spawned-fuzz: strategy {}, seed {}",
        strategy(scenario.sched),
        scenario.seed
    );
    if let Some(tape) = &run.tape {
        let dir = std::env::var_os("SPAWNED_FUZZ_TAPE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("spawned-fuzz"));
        let path = dir.join(format!("failure-{:016x}.tape", tape_hash(tape)));
        match tape.save(&path) {
            Ok(()) => eprintln!("spawned-fuzz: decision tape {}", path.display()),
            Err(e) => eprintln!("spawned-fuzz: could not save tape {}: {e}", path.display()),
        }
    }
    if std::env::var_os("SPAWNED_FUZZ_SCENARIO").is_some() {
        eprintln!("spawned-fuzz: scenario {scenario:#?}");
    }
    std::process::abort();
}

fn tape_hash(tape: &Tape) -> u64 {
    tape.to_text().bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ b as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Decode an input of the base format ([`Format::Base`]: every input
/// committed before fault injection, `fuzz/seeds` and the older
/// `fuzz/regressions`).
pub fn decode(bytes: &[u8]) -> Option<Scenario> {
    decode_as(bytes, Format::Base)
}

/// Decode an input of the fault format ([`Format::Faults`]: the fuzz
/// target's format before the unified-start generator).
pub fn decode_faults(bytes: &[u8]) -> Option<Scenario> {
    decode_as(bytes, Format::Faults)
}

/// Decode an input the way the fuzz target does ([`Format::Start`]).
pub fn decode_start(bytes: &[u8]) -> Option<Scenario> {
    decode_as(bytes, Format::Start)
}

pub fn decode_as(bytes: &[u8], format: Format) -> Option<Scenario> {
    use arbitrary::{Arbitrary, Unstructured};
    if bytes.len() < <Scenario as Arbitrary>::size_hint(0).0 {
        return None;
    }
    Scenario::decode_with(Unstructured::new(bytes), format).ok()
}

/// Regression check: `input` (base format) must pass under its own seed and
/// strategy and under the strict replay of `tape`.
pub fn assert_passes(input: &[u8], tape: Option<&str>) {
    assert_passes_as(input, tape, Format::Base);
}

/// [`assert_passes`] for an input of the fault format.
pub fn assert_passes_faults(input: &[u8], tape: Option<&str>) {
    assert_passes_as(input, tape, Format::Faults);
}

/// [`assert_passes`] for an input of the fuzz target's format.
pub fn assert_passes_start(input: &[u8], tape: Option<&str>) {
    assert_passes_as(input, tape, Format::Start);
}

fn assert_passes_as(input: &[u8], tape: Option<&str>, format: Format) {
    let scenario = decode_as(input, format).expect("regression input does not decode");
    let run = execute(&scenario, None);
    assert_eq!(run.failure, None, "scenario fails under its own schedule");
    if let Some(text) = tape {
        let tape = Tape::parse(text).expect("regression tape does not parse");
        let mut failure = execute(&scenario, Some(&tape)).failure;
        // After a fix the recorded schedule may no longer apply exactly
        // (other tasks, other picks): follow it as far as it goes instead.
        if failure
            .as_deref()
            .is_some_and(|f| f.contains("replay diverged"))
        {
            let body = |seed: u64| run_body(scenario.clone(), seed);
            failure =
                sim::run_with(tape.seed, Some((&tape, sim::ReplayMode::Permissive)), &body).failure;
        }
        assert_eq!(failure, None, "scenario fails under its recorded tape");
    }
}

/// Process-wide setup: a quiet panic hook (injected panics are expected and
/// libfuzzer-sys's hook would abort on them) and simulator limits suited to
/// short runs. `SPAWNED_FUZZ_VERBOSE=1` keeps the default hook.
pub fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("SPAWNED_FUZZ_VERBOSE").is_none() {
            std::panic::set_hook(Box::new(|_| {}));
        }
        for (key, value) in [
            // A scenario that needs millions of polls is a livelock.
            ("SPAWNED_SIM_MAX_STEPS", "2000000"),
            // libFuzzer's -timeout bounds wall time; skip the per-poll clock.
            ("SPAWNED_SIM_POLL_TIMEOUT", "0"),
        ] {
            if std::env::var_os(key).is_none() {
                std::env::set_var(key, value);
            }
        }
    });
}
