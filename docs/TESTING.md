# Actor testing and reliability campaigns

Canary regressions: `cargo test -p spawned-concurrency --features diagnostics,metrics --test canary_feedback --test context_exit`
checks named incomplete reports, active-turn cleanup, explicit exit reasons and
structured supervisor events. Run the same tests without `diagnostics` to check
the uninstrumented path. CI pipes the metrics example through
`scripts/check-metrics-exposition.py` (Prometheus Python client 0.21.1) and rejects
the old undeclared-max output as a negative control. Explicit exit reasons also
produce a real lifecycle trace.

Run `cargo test -p spawned-concurrency --test actor_scenarios`.

The [capability examples](../examples/capabilities/README.md) demonstrate useful
application behavior separately from these test oracles. CI runs their finite
programs and assertions; examples for future APIs are listed in the
[roadmap](../ROADMAP.md#examples-to-add).

## Testing user actors: `spawned-test`

The `spawned-test` crate (`testing/`) is the user-facing test kit: closure-backed
mocks that answer any `#[protocol]`, `Recipient<M>` probes, harness helpers that
fail with a report instead of hanging, and fault injection through public
lifecycle APIs. See the [guide](GUIDE.md#testing-your-actors) and the
[test kit example](../examples/capabilities/src/bin/test_kit.rs).

```sh
cargo test --locked -p spawned-test
cargo test --locked -p spawned-test --no-default-features   # Tokio-free threads helpers
cargo run --locked -p spawned-capability-examples --bin test_kit
```

Its own suites cover both modes (`tasks_kit`, `threads_kit`) and the Ethlambda
protocol-stub pattern it replaces (`ethlambda_pattern`). `linearizability`
validates the history checker (`spawned_test::linearizability`) against known
register, key-value and FIFO-queue histories (stale read, lost write,
read-your-write, new-old inversion, pending operations that must or may have
taken effect), a brute-force reference on 512 generated histories, generated
sequential histories that must always pass, and a 5,000-operation history; run
`cargo test --release -p spawned-test --test linearizability -- --ignored --nocapture`
for the scale table. It has no controlled
scheduler: ordering exploration and replay (roadmap ranks 20-22) are later work
in the same crate.

## How spawned is verified

No single tool shows that an actor runtime is correct. Spawned uses layers, and
each one catches bugs the others cannot:

1. **Design.** TLA+ models of supervision (`Supervision`), restart cohorts
   (`Cohorts`), supervisor trees (`NestedSupervision`) and ordered system
   shutdown (`Coordinator`). TLC explores every reachable state of a small
   configuration and checks the invariants: at most one live generation, the
   restart budget is never exceeded, shutdown runs in reverse order, nothing is
   admitted after close. Apalache then proves the safety invariants
   *inductive*: every step from any state that satisfies them keeps them, so
   the result covers all states of a configuration size, with no depth bound.
   Every proof has negative controls (deliberately broken models, including
   real bugs we fixed) that must fail, so a check cannot pass vacuously.
2. **Model to code.** Tests record lifecycle traces from the real Rust code and
   TLC checks that each trace is a behaviour the model allows. A trace the
   model rejects means the code and the design disagree.
3. **Interleavings.** Loom explores every thread interleaving of small
   primitives (cancellation, ready gate, wakeups) under the Rust memory model.
   The deterministic simulation backend runs whole tests on a seeded,
   single-threaded executor with virtual time; every scheduling choice is
   recorded, so a failure replays exactly from its seed and shrinks to a
   minimal schedule. Besides random schedules it can search with PCT and
   bounded depth-first exploration. ThreadSanitizer and single-CPU runs cover
   the real multithreaded runtime.
4. **Faults.** Failpoints inject panics, errors, delays and yields at 16 named
   sites in spawned's own lifecycle code. The panic-safety suite panics in
   every user callback in turn (including `Drop`, tracing subscribers and
   factories); the cancellation-safety suite drops every public future at
   every await point; LeakSanitizer and leak assertions check that nothing
   outlives shutdown.
5. **Behaviour.** Proptest generates crash, exit and shutdown scripts for every
   supervision strategy. Metamorphic tests run one workload on every backend
   and require the same observable result. A Porcupine-style linearizability
   checker (`spawned_test::linearizability`) checks concurrent request
   histories of about 1,000 operations against a real actor. Coverage-guided
   [scenario fuzzing](#scenario-fuzzing-fuzz) generates whole programs
   (actors, links, monitors, timers, supervisor trees, system shutdowns) on
   the simulator and checks the semantics contract after every run.
6. **Code and tests.** Kani proves small functions (backoff, jitter, the
   restart window, recovery ids) free of overflow and panics for all inputs in
   a bound. `cargo-mutants` breaks the code on purpose and requires some test
   to fail. Size and stack-depth budgets catch handle, future and stack
   growth. Every crate is `#![forbid(unsafe_code)]`, so the compiler rules out
   undefined behaviour and Miri is not needed yet. `cargo-semver-checks`,
   `cargo-hack`, `cargo-deny` and `cargo-audit` guard the public API, feature
   combinations and dependencies.
7. **Real workloads.** Client compatibility CI ([details](#client-compatibility)) builds and tests
   Ethrex and Ethlambda against spawned changes, and canary nodes run both clients on the
   Hoodi testnet, comparing shutdown time, restarts, saved state and resource
   use with the clients' main branches, including runs that kill supervised
   actors on purpose.

The [semantics contract](design/semantics.md) maps each guarantee to the layer
that checks it. In short: TLA+ and Apalache check the design, trace validation ties the code to
the design, simulation and Loom cover interleavings, failpoints and the safety
suites cover faults, Kani and mutation testing harden functions and tests, and
the clients and canaries check real use. A bug fix always comes with a test
that reproduces it ([reproducing-test rule](#reproducing-test-rule)).

## How databases test, and how spawned compares

Databases have the strongest testing culture in industry, because a bug
silently loses data. Spawned borrows their techniques deliberately; this
section maps each one to what spawned does and lists where it is still behind.

### What the best databases do

1. **Deterministic simulation (FoundationDB, TigerBeetle's VOPR).** The whole
   system, including network, disk, clock and other machines, runs on one
   seeded, single-threaded simulator that injects faults reality rarely
   produces: machines dying mid-write, partitions, disk errors, clock jumps.
   Every failure replays exactly from its seed, and simulation runs constantly.
2. **Fault injection at every point (SQLite, FoundationDB's `BUGGIFY`).**
   SQLite fails every allocation, every I/O and every possible crash point in
   turn and checks the database stays consistent. `BUGGIFY` points make code
   misbehave on purpose under simulation.
3. **Formal specifications (AWS, MongoDB, CockroachDB, TiDB).** AWS specifies
   systems such as DynamoDB and S3 in TLA+ before building them. Checking
   traces of the real code against the spec keeps the two from drifting.
4. **Proving the tests work (SQLite).** About 600 lines of test per line of
   code, 100% branch coverage at the machine-code level (MC/DC), and checks
   that deliberately broken builds fail the suite.
5. **Fuzzing and differential or metamorphic testing (SQLite, CockroachDB,
   DuckDB).** Generated workloads compared against a reference, or the same
   workload under different configurations that must agree.
6. **Black-box consistency checking (Jepsen).** The real system on real
   machines under partitions, crashes and clock skew; every operation's history
   is checked for linearizability.
7. **Long soak and chaos runs (CockroachDB's roachtest, TiDB's Chaos Mesh).**
   Days of load with injected failures, watching for leaks and slow decay.
8. **Production as the last test.** Canaries, staged rollouts and invariant
   monitors on live systems.

### What spawned does

| Database practice | Spawned's equivalent |
|---|---|
| Deterministic simulation | The [simulator](#seeds-and-decision-tapes-under---cfg-spawned_sim): a seeded single thread with virtual time; decision tapes that replay exactly and shrink to a minimal schedule; PCT and bounded exploration. The simulated suites are a required CI check (`sim`) |
| Fault injection | Failpoints at named sites in the lifecycle code; suites that panic in every user callback and drop every public future at every await point |
| Formal specifications | TLA+ models of every lifecycle protocol, each invariant with a negative control that must fail; Apalache proofs of the safety invariants |
| Specs tied to the code | Trace validation of real runs against the models, trace coverage, and the required `model-sync` check: code that changes modelled behaviour without its model fails CI |
| Proving the tests work | The [planted-bug matrix](#planted-bug-sensitivity) (all 24 realistic bugs of the six-layer run caught, each by two or more layers; each later bug, added with the fix it guards, caught by the layers it targets), `cargo-mutants`, and the [semantics coverage](#semantics-coverage) matrix (a check that fails for all 51 guarantees) |
| Fuzzing, metamorphic testing | The coverage-guided [scenario fuzzer](#scenario-fuzzing-fuzz) with contract oracles; one workload on every backend must give the same result |
| Linearizability checking | A Porcupine-style checker over concurrent request histories |
| Memory-model checking | Loom, ThreadSanitizer, LeakSanitizer and Kani proofs |
| Soak and chaos | The [soak harness](#soak-harness) (hours of churn with leak gates, before each release); fault-injection canaries that crash supervised actors inside real clients |
| Production | Ethrex and Ethlambda canaries on testnet and mainnet, compared with the clients' main branches |

### Where spawned is behind, and the plan

1. **Simulating the environment.** FoundationDB simulates network and disk,
   where most distributed bugs live. Spawned's simulator controls actors and
   time only. The determinism backlog (ROADMAP tier 3: clock and randomness
   interception, `spawn_blocking`, timers) and actor-owned I/O with a simulated
   network (rank 22a) close this, so a whole client node with peers,
   partitions and crashes can run from a seed.
2. **Volume.** FoundationDB and TigerBeetle simulate continuously. Spawned's
   simulator and fuzzer run in CI and by hand; continuous seeds are the
   cheapest way to find what is left once scheduled runs are enabled.
3. **Code coverage.** SQLite measures branch coverage; spawned measures
   guarantee and model-action coverage. Adding code coverage of the simulated
   suites would show untested paths directly.
4. **Production monitors (rank 5c).** The TLA+ invariants as live checks
   inside canary nodes.
5. **An external audit.** A Jepsen-style review of the semantics contract and
   the models by someone outside the project, a 1.0 requirement.

## Verification layers

Status of each layer. "Planned" items are tracked in the
[roadmap](../ROADMAP.md#database-grade-testing-program).

| Layer | Tool | Catches | Status |
|---|---|---|---|
| Design | TLA+ and TLC | Holes in lifecycle, restart and shutdown rules | `Supervision`, `Cohorts`, `NestedSupervision` and `Coordinator` models in `verification/tla`, run in CI |
| Design, unbounded depth | Apalache inductive invariants | An invariant that a state TLC never reached would break | Safety invariants of all four models proven inductive at fixed sizes, with negative controls; `tla-apalache` CI job |
| Design, any size | TLAPS or Veil | An invariant that fails only for larger configurations | Planned ([verification tools](research/verification-tools.md)) |
| Spec and code | Trace validation | The implementation doing something the model forbids | Real OneForOne, cohort, nested, deferred-reply, job and base-lifecycle (exit signals, links, monitors, D, publication) traces plus invalid-trace and model-mutation controls |
| Spec and code coverage | Trace coverage (`verification/tla/trace_coverage.py`) | Model actions, states and transitions no test ever reaches | Report on every PR (actions covered by the dedicated trace tests may not regress); whole test suite weekly. See [trace coverage](#trace-coverage) |
| Spec and code in sync | `scripts/check-model-sync.py`, `verification/model-map.toml` | A PR changing modelled code without its model; a trace event no trace spec replays; a model no real run is checked against; trace coverage going down | `model-sync` job on every PR. See [model sync](#model-sync) |
| Primitives | Loom | Atomic and memory-ordering bugs in cancellation, ready gate and wakeups | In CI; expand to reply slots and mailbox publication versus shutdown |
| Whole runtime, deterministic | Simulation backend for `spawned-rt::tasks` (random, PCT, bounded DFS) | Async races, replayed from a seed with virtual time | In CI (`sim` job, [simulated suites in CI](#simulated-suites-in-ci)) |
| Resource stability | Soak harness (`concurrency/benches/soak`) | Memory, file descriptors, threads, tasks and registry entries growing over hours of actor churn and restarts | Run by hand before each release, never in CI ([soak harness](#soak-harness)) |
| Behaviour drift | Behaviour snapshots | Silent changes to lifecycle traces, shutdown reports and exit reasons in about 30 standard scenarios | Planned |
| Model-derived tests | Tests generated from the TLA+ models | Interesting model states (a crash during backoff while shutdown starts, a restart racing a deadline) that no hand-written test reaches | Planned, after trace coverage |
| Time | Clock-jump tests | Timers and backoff misbehaving on paused time or large forward and backward clock jumps | Planned |
| Continuous runs | Nightly runs on a dedicated server | Bugs that need hours of simulator seeds, fuzzing, failpoint schedules and soak to appear | Planned (on hold) |
| Generated scenarios | Coverage-guided fuzzing on the simulator (`cargo-fuzz`, `arbitrary`) | Bugs in operation sequences nobody wrote a test for, each replayable from a seed | Smoke run on PRs, long campaign by hand before a release ([scenario fuzzing](#scenario-fuzzing-fuzz)) |
| Whole runtime, randomized | Shuttle | Scheduling races in multi-actor tests too large for Loom | Not started |
| Memory safety | ThreadSanitizer | Data races | In CI; Miri waits until unsafe code is proposed (all crates `#![forbid(unsafe_code)]`) |
| Scheduling pressure | `taskset -c 0`, one Tokio worker | Code that assumes parallel progress; races that need preemption on one core | `single-cpu` CI job |
| Rare lifecycle paths | Failpoints (`BUGGIFY`-style) | Restart, shutdown, placement and registration windows reached on purpose | `failpoints` feature, compiled out by default ([failpoints](#failpoints)) |
| Callback panics | Panic-safety suite | A panic in user or foreign code (handlers, `Drop`, subscribers, factories) losing the exit reason or skipping cleanup | In CI ([cross-backend, cancellation and panic safety](#cross-backend-cancellation-and-panic-safety)) |
| Cancellation | Cancellation-safety suite | State left inconsistent when a public future is dropped at an await | In CI |
| Leaks | LeakSanitizer, `leaks.rs` | Actors, threads, tasks, registry entries and handle cycles that outlive shutdown | LSan job beside TSAN; leak assertions in every test run ([CI hardening](#ci-hardening)) |
| Behaviour | Proptest supervisor scripts | Wrong outcomes for generated crash, exit and shutdown sequences | In CI ([generated supervisor policy scripts](#generated-supervisor-policy-scripts)) |
| Cross-backend | Metamorphic tests | Backend-specific differences in replies, exits and per-sender order | In CI |
| Request semantics | Linearizability checker (`spawned_test::linearizability`) | Lost writes, stale reads and reordering in concurrent request histories | In CI |
| Full functional proofs | Verus or Creusot | Restart budget, backoff window and generation logic wrong for inputs beyond Kani's bound | Later, once the APIs settle |
| Pure arithmetic | Kani | Overflow, panics and off-by-one in backoff, jitter, the restart window and recovery ids, for all inputs in a bound | `concurrency/src/kani_proofs.rs`, weekly and on `concurrency/src` PRs |
| Test quality | cargo-mutants | Tests that still pass when the code is broken | Weekly over supervision and system code |
| Resource budgets | `future_layout`, `stack_budget` | Growth of handles, futures and lifecycle stack depth (a real client stack overflow before v0.7.1) | Sizes and stack budgets in CI (`future_layout`, `stack_budget`) |
| Compatibility | cargo-semver-checks | Unexpected public API removals | In CI |
| Macro misuse | trybuild compile-fail tests | `#[protocol]` and `#[actor]` misuse that compiles or gives an unclear error | In CI on the pinned toolchain ([macro diagnostics](#macro-diagnostics)) |
| Feature separation | cargo-hack | Missing dependencies hidden by dev-dependency feature unification | CI builds each library feature, default, no-default and all features without dev dependencies |
| Supply chain | cargo-deny, cargo-audit | Vulnerable, unmaintained or unsound dependencies; license and source drift | `supply-chain` CI job; accepted advisories listed in `deny.toml` |
| Flakiness | cargo-nextest with retries | Tests that pass only on retry | Nightly `flaky-tracking` job; a retry is reported, never silently passed |
| Client compatibility | Ethrex and Ethlambda builds and tests against spawned | Changes that break real users (API, behaviour, stack depth) | `client-compat` workflow: nightly, push to main, `client-compat` PR label ([details](#client-compatibility)) |
| Production | Hoodi canaries; lifecycle monitors derived from the TLA+ invariants | Regressions in real nodes; a live run breaking a modelled invariant | Canaries run manually; monitors planned ([roadmap](../ROADMAP.md) rank 5c) |
| Production, under pressure | Canary faults: cgroup memory and CPU limits, `tc netem` or toxiproxy network faults, clock skew | Restart and shutdown bugs that appear only under resource pressure | Planned |
| Performance regressions | Instruction-count gate; dhat allocation budgets; open-loop load (HdrHistogram) | Hot-path slowdowns; per-message allocation growth; tail latency hidden by coordinated omission | Gate on PRs (`perf-gate.yml`); allocation budgets and open-loop load planned ([test techniques](research/test-techniques.md)) |
| Platforms | Linux and macOS, x86 and arm64 CI jobs | Ordering, affinity and atomics assumptions tied to one platform | Planned ([test techniques](research/test-techniques.md)) |
| Distribution | Simulated network, Jepsen-style histories | Loss, delay, partitions and reordering between nodes | Only with a remote transport ([roadmap](../ROADMAP.md) rank 22a) |

The fuller rationale is archived in the
[verification strategy note](https://github.com/lambdaclass/spawned/blob/efba24340a01df82f872ec422b9dbaf48f897b04/legacy/docs/research/verification-strategy.md).

### API and feature checks

```sh
python3 scripts/check-api.py features
python3 scripts/check-api.py semver   # baseline and release type from verification/api/release.json
```

Install cargo-hack 0.6.46 for the first command. CI pins cargo-semver-checks
0.51.0 and its Rust 1.99.1 rustdoc producer together through Nix for the second;
see `.github/workflows/ci.yml`. The feature matrix uses Rust 1.93.0. It refreshes
an isolated copy at `target/feature-check/source` because cargo-hack's
`--no-dev-deps` rewrites manifests and the lockfile. Builds use the stable
`target/feature-check/build` directory, separate from ordinary Cargo builds.
A nonblocking POSIX file lock prevents concurrent checks from modifying the same
copy; Linux and macOS are supported. A custom `CARGO_TARGET_DIR` relocates this
whole feature-check subtree. The baseline policy is validated before any builds.
The semver tool handles `--baseline-rev` directly; no Python 3.12 tarfile APIs are
used. The script is compatible with Python 3.9+.

Defaults and metrics must pass the strict patch policy against v0.6.0. The
no-default configuration is intentionally breaking in v0.7: CI also compares it
with and without metrics, and requires exactly the reviewed missing-item list in
`verification/api/v0.6.0-no-default.json`. New removals, missing diagnostics and
tool/build failures fail the job. It separately requires the documented migration
(`default-features = false, features = ["async"]`) to pass the strict comparison.
This does not make raw no-default builds patch-compatible; see the
[migration guide](MIGRATION.md#cargo-features-and-protocol-attributes).
Negative controls exercise the narrow exception. These checks do not prove
behavioral, macro expansion or every generic API interaction; native integration
and dependency-graph checks remain separate.

Protocol expansion regressions cover `Debug` and custom supertraits, direct and
configured handles, handwritten fakes, cfg methods and rejected conditional
timeouts, plus owner-crate `Box<T>`/`&T` forwarding implementations of protocols
and converters. Public impls remain concrete ActorRef/configured-ActorRef types;
shared private transport helpers do not introduce an uncovered blanket impl.
A real two-crate contract/consumer fixture also checks concrete and
generic downstream fakes and `where Self: Debug`; a same-crate compile test alone
would not establish that coverage.

```sh
python3 -m unittest discover -s scripts/tests
cargo test --locked -p spawned-concurrency --test protocol_compile --test protocol_timeouts
cargo test --locked -p spawned-capability-examples --test cross_crate_protocol
```

### Generated supervisor policy scripts

`supervisor_policies` runs up to four children through generated crash, normal
stop, explicit shutdown and tree-close scripts. An independent generation and
retirement oracle checks all restart strategies and modes, collateral Temporary
retirement, fresh factory generations and no resurrection after retirement or
closure. Successful request fences verify the generation actually serving work.
A fixed case keeps retired Transient/Temporary slots across later recoveries.
Every child is inspected before waiting on existing generation notifications;
a negative control keeps a stalled earlier child from hiding a later extra
reconstruction. Typed generated actions and policies shrink directly.

This generated suite uses zero backoff and a high, unexhausted restart budget;
it does not claim budget-exhaustion or shutdown-during-backoff coverage.
Those are controlled cases in `supervision` (`restart_budget_is_shared_between_siblings_and_exhaustion_closes_tree`,
`shutdown_during_backoff_prevents_new_factory_invocation`) and
`supervision_strategies` (`cohort_reconstruction_charges_one_restart_per_round`).

```sh
cargo test --locked -p spawned-concurrency --test supervisor_policies
PROPTEST_CASES=512 PROPTEST_RNG_SEED=20261109 cargo test --locked -p spawned-concurrency --test supervisor_policies
```

The default is 32 generated scripts; the extended workflow runs 1,000 and TSAN
runs eight. Inputs shrink and failure seeds persist through proptest. Each
action waits for a settled boundary; this suite does not control Tokio/OS
scheduling or replace the concurrent recovery/shutdown tests and trace models.
Real client recovery under fault injection remains a separate application rollout gate.

## Semantics coverage

Audit of every guarantee in the [semantics contract](design/semantics.md)
(2026-11-11, PR #246). A guarantee counts as **covered** when every clause has
a check that fails if the clause breaks; a test that only runs the path, a
sleep-bounded "nothing happened" window or an example that prints does not
count. **Partial** means some clause is only exercised or holds by
construction. The contract's "Checked by" lines name the checks.

Modes: A `Backend::Async`, B `Blocking`, T `Thread`, N threads mode,
G `async_group`, TG `thread_group`, P `pinned_group` (Linux), Sim the
deterministic simulator (seed sweeps, or PCT and bounded DFS where marked),
Fz the scenario fuzzer's oracles (simulator, Async and async groups only),
Model TLA+/Apalache/Kani.

Totals: 50 guarantees. Before this audit 31 covered, 18 partial, 1 unchecked
(D5, only a nightly `#[ignore]` stress test). After: 46 covered, 4 partial;
with the follow-up PR #255 (T4 threads clocks), 47 covered, 3 partial; with
the 0.9 gap checks (L3, L7, X7, below), 50 covered; supervised `ignore` adds
V10 (51 guarantees, all covered).
Mutation checks on the new tests: removing the run loop's stop-before-receive
check fails `sim_ordering::stop_discards_*` and `tasks_contract::stop_window_*`;
giving collateral children their own backoff fails
`supervision_contract::collateral_children_add_no_backoff` (600 ms instead of 200 ms).

| Id | Strongest checks | Modes | Before → after | Still unchecked |
|---|---|---|---|---|
| M1 | `request_histories` linearizability; `*_contract::hooks_and_turns_*` (read-modify-write across an await); `sim_ordering::turns_*` | A B T N G TG, Sim (PCT, DFS) | partial → covered | |
| M2 | `semantics_gaps::*::exit_and_down_follow_*` (`Down`/`Exit` behind messages) | A B T N | covered | no priorities: by construction |
| M3 | `cross_backend` (independent oracle per workload) | A B T N G TG P, Sim (A, G) | covered | Sim skips fan-out and monitor workloads |
| M4 | `supervision::one_for_one_uses_fresh_state_*`; `*_contract::actor_ids_are_never_reused` | A B T N G TG, Sim | partial → covered | |
| M5 | `*_contract::dropping_every_actor_ref_keeps_the_actor_running`; `leaks` | A B T N G TG | partial → covered | |
| D1 | `actor_scenarios` fences; `cross_backend`; `sim_ordering::per_sender_fifo_*`; Fz | A B T N G TG P, Sim (PCT, DFS) | covered | |
| D2 | `actor_scenarios` exact logs; `request_histories`; Fz | A B T N, Sim | covered | |
| D3 | `*_contract::stop_window_*` (sends after the stop and from `stopped()` are `Ok`, never handled); `mailbox_admission_loom` | A B T N G TG, Loom | partial → covered | |
| D4 | threads/tasks unit tests; `mailbox_drop_panic`; `*_contract::stop_window_*` and `sim_ordering::stop_discards_*` (payloads dropped and reply senders closed when `join()` returns) | A B T N G TG, Sim (PCT, DFS) | partial → covered | |
| D5 | `*_contract::unbounded_mailbox_*` (100,000 sends behind a blocked handler) | A B T N G TG | unchecked → covered | |
| R1 | `actor_scenarios`; `failure_windows` (all three outcomes); Fz | A B T N, Sim | covered | `RequestTimeout` not on groups |
| R2 | `actor_scenarios`; `sim_ordering::per_sender_fifo_*`; Fz | A B T N, Sim (PCT, DFS) | covered | |
| R3 | `protocol_timeouts` precedence; `tasks_contract::default_request_timeout_*` (4.9 s Ok, 5.1 s timeout, no timer before first poll) | A N, Sim | partial → covered | send-only methods: by type (no `Response`) |
| R4 | `cancellation_safety`; `request_histories` pending ops | A B T G TG, Sim | covered | |
| R5 | `semantics_gaps::*::panicking_request_handler_*`; `cross_backend` | A B T N G TG P | covered | |
| L1 | `sim_ordering::turns_*`; `*_contract::hooks_and_turns_*`; Fz; v0.9: `start_contract::*::init_outcomes_*` (no `stopped()` after any failed start), `early_stop_regression::stop_in_started_*` | A B T N G TG, Sim (PCT, DFS) | covered (A only) → covered | |
| L2 | `startup_admission`; `execution_groups::failed_startup_*`; `tasks_contract::managed_readiness_*` (historical `ready()`); v0.9 every placement: `start_contract::*::ready_then_immediate_crash_*`, `Start!ReadyIsFinal`, `Start!ReadyOnlyWhileOpen`; `start_commit_loom::ready_commit_races_scope_close` | A N G TG, Sim (G), Model, Loom | partial → covered | |
| L3 | `context_exit` (first reason wins); `sim_ordering::turns_*` (stop never splits a turn); `*_partial::stop_reason_precedence_through_cleanup` (every requested reason x second request, `stopped()` panic, kill then `stopped()` panic, destructor panic after D) | A B T N G TG, Sim | partial → covered | |
| L4 | `exit_signal_matrix`, `context_exit`, `panic_safety`; `shutdown_payload` (`{shutdown, Term}`: `join`, `Down`, trapped `Exit`, untrapped linked peer, exit signals, metrics class) | A B T N G TG | covered | owned by #240 |
| L5 | `foreign_panics` (strict); `tasks_contract::panics_in_hooks_*` | A B T N G TG | covered (B, T unchecked) → covered | |
| L6 | `mailbox_drop_panic` (5 placements x 1/2/256), `native_mailbox_drop`, lifecycle traces | A B T N G TG | covered | not simulated (subprocesses) |
| L7 | `shutdown_publication`; `*_contract::stop_window_*`; `sim_ordering::stop_discards_*`; `src/tasks/actor/monitor_cleanup_regressions.rs::observer_cancels_its_monitors_before_publishing_its_exit` (wake order on a current-thread runtime) | A B T N G TG, Sim | partial → covered | monitor ordering only on A (the cleanup is shared with threads mode) |
| L8 (v0.9) | `Start.tla` (8 configurations, 40 controls); start traces (24 scenarios, 24 recorded-trace controls); `start_contract::*::{init_outcomes_*, names_*}`, `tasks_mode::{start_link_through_dead_context_is_refused, stuck_started_reports_pending_*}`; `link_fence_loom::start_edge_commit_races_parent_exit_begin`; `start_commit_loom::{two_commits_one_name, ready_commit_races_timer, ready_commit_races_scope_close, cross_group_commits}` (the lock order); `start_sim` (PCT and DFS) | A T N G TG, Sim, Model, Loom | new: covered | the fuzz layer of design 16.4 (the simulator races of 16.3 are `start_sim`) |
| L9 (v0.9) | `Start!KillBeforeDIsKilled`, `Start!IgnoredExitsNormal`, `Start!ReadyReturnCommitsReady` (control `AdminStopFailsInit`: a held administrative stop waits for the start); traces `kill_and_admin_stop_during_started`, `parent_exit_during_child_started`; `start_contract::*::init_outcomes_*` (every row but 1-3 per mode), `trapping_child_with_parent_exit_*` | A N, Model | new: covered | rows 2-3 not in threads mode tests |
| L10 (v0.9) | `Start!ContinueFirst`; trace `continuation_precedes_queued_messages` and its control; `start_contract::*::continuation_*` | A N, Model | new: covered | |
| X1 | `actor_scenarios` monitor races; `exit_signal_matrix`; Fz | A B T N, Sim | covered | owned by #240 |
| X2 | unit `demonitor_*`, `closed_monitor_table_*`; `leaks` | A N | covered | demonitor checks use a bounded window |
| X3 | unit link tests; `exit_signal_matrix`; Fz | A N, Sim | covered | owned by #240; threads lacks the Normal and chain variants (after #240) |
| X4 | `kill_links` | A N | covered | owned by #240 |
| X5 | unit link tests; `link_regression_tests`; v0.9: `Start!LinkBeforeStarted`, `Start!EdgeOnlyToRunningParent`, the trace control "edge committed after started() began", `link_fence_loom::start_edge_commit_races_parent_exit_begin`, `start_contract::*::start_link_through_dead_context_is_refused`/`names_and_refusals` | A N, Model, Loom | covered | owned by #240 |
| X8 (v0.9) | `Start!{FailureFlushed, NoticeOnce, NoLostNotice, TimeoutContained, AbandonedNoticeDelivered}`; traces with diverted, dropped and handed-on notices and their controls; `start_contract::*::failed_start_notices_*`, `tasks_mode::{abandoned_start_monitor_*, init_timeout_never_reaches_the_parent}` | A N, Model | new: covered | |
| X6 | `link_regression_tests` | A | covered | owned by #240 |
| X7 | `semantics_gaps::*::exit_and_down_follow_*`; `sim_ordering::exit_and_down_follow_the_last_message_*`; `*_partial::linked_stop_waits_for_the_running_handler_*`; Fz | A B T N G TG, Sim (PCT, DFS) | partial → covered | |
| V1 | `supervisor_policies` oracle; `supervision::restart_modes_*` (real `Normal`, `Shutdown`, `Shutdown` with a payload and panic exits); `shutdown_payload::*_restart_table_*` (payload on G and TG); `Supervision!RestartFollowsPolicy`, `TemporaryStartsOnce` (`MCSupervisionTemporary`) | G, Sim, Model | covered | |
| V2 | Cohorts invariants; `supervision_strategies`; `cohort_trace`; `supervision_contract::concurrent_failures_coalesce_*` | G, Sim, Model | covered | reverse stop order only via trace conformance |
| V3 | `*!AtMostOneGeneration`; factory asserts no live generation; Fz | G TG, Sim, Model | covered | |
| V4 | `*!PublishedIsLive`; `supervision_contract::queued_messages_are_not_replayed_*`; Fz | G, Sim, Model | partial → covered | |
| V5 | `Supervision!BudgetBounded`; Kani; budget tests | G, Sim, Model | covered | owned by #240 (rank 5f) |
| V6 | Kani backoff harnesses; `backoff_exponent_resets_*`; `supervision_contract::collateral_children_add_no_backoff` | G, Sim, Kani | partial → covered | jitter only by Kani and unit tests |
| V7 | `Supervision!ReadyMeansAllStarted`; startup tests | G, Sim, Model | covered | owned by #240 (rank 5f) |
| V8 | `NestedSupervision` invariants; `nested_supervision`; `tree_trace` | G TG, Sim, Model | covered | |
| V9 | Supervision invariants; failpoints; `supervision_contract::message_backlog_does_not_delay_restart`; Fz | G TG P, Sim, Model | partial → covered | |
| V10 | `Supervision!IgnoredNotRestarted`, `Cohorts!RoundCoversRange` (with model and recorded-trace controls); `supervised_ignore`; `supervision_trace`/`cohort_trace` ignore scenarios | G, Sim, Model, Fz | covered | added with supervised `ignore` (0.9); the fuzzer generates factory and `Init::ignore()` ignores (V1 OneForOne, V2 cohort rounds, V7 initial start, below) |
| S1 | `Coordinator!Safety`; `execution_groups`; `execution_profiles` (`Capacity`); `supervision_contract::admission_is_closed_*` | G TG, Sim, Model | partial → covered | |
| S2 | `Coordinator!OrderedShutdown`; `system_shutdown_orders_*`; `cross_backend::ordered_system_shutdown_matches` | G TG P, Sim, Model | covered | |
| S3 | `Coordinator!Safety`, `CoordinatorInd` steps; `execution_groups`; `supervision_contract::dropping_a_system_shuts_down_*` (non-blocking drop, 5 s grace) | G, Sim, Model | partial → covered | |
| S4 | `src/system.rs::coordinator_fault_*`; failpoints | G, Model | covered | not simulated (failpoints) |
| S5 | `execution_groups`, `supervision`, `src/registry.rs` tests; Fz | G, Sim | covered | |
| S6 | `execution_groups::ambient_actor_*`; `tasks_contract::unmanaged_tasks_and_threads_*` | G | partial → covered | |
| S7 (v0.9) | `Start!InheritedPlacement`, `CapacityRespected`; trace `inherited_thread_group_capacity` and its control; `start_contract::tasks_mode::{link_and_monitor_inherit_*, inherited_start_into_full_thread_group_*}` | G TG, Model | new: covered | pinned shards and the Blocking/Thread backends are not asserted (no backend query) |
| S9 (v0.9) | `Start!{NameUnique, NameKeptWhileLive, NoOverlapOnReuse, NameFreeBeforeObservation}`; trace `named_start_clash_and_release` and its controls; `start_contract::*::names_*`; `start_commit_loom::two_commits_one_name` | A N, Model, Loom | new: covered | |
| T1 | `semantics_gaps::tasks::send_after_fires_once_*` (paused time); `resource_cleanup`; `cross_backend::timers_match` | A B T N G TG P | covered | |
| T2 | `semantics_gaps::tasks::send_interval_is_fixed_delay_*` (paused time) | A | covered | threads by construction |
| T3 | `semantics_gaps::tasks::timers_are_not_carried_*`; `tasks_contract::managed_timers_run_on_the_group_*` | G | partial → covered | `send_message_on` in threads |
| T5 (v0.9) | `Start!TimeoutNeverKillsReady`; traces `init_timeout_waiting`, `abandoned_timeout_delivers_killed` and the control "init timer wins after a ready commitment"; `start_contract::tasks_mode::{init_timeout_never_reaches_the_parent, stuck_started_reports_pending_*}`; `start_commit_loom::ready_commit_races_timer` | A, Model, Loom | new: covered | threads mode; the timer under the simulator's virtual time |
| T4 | paused-time tests and the simulator clock; `src/threads/timer_tests.rs::threads_send_*`; `supervision::native_restart_window_expires_on_the_monotonic_clock` | A N TG, Sim | partial → covered | |
| P1 | `panic_safety`; `foreign_panics`; `mailbox_drop_panic`; failpoints | A B T N G TG | covered | not simulated |
| P2 | `panic-abort` CI job; `foreign_panics::panicking_panic_hook_*` | A N | covered | no observer for `Down`/`Exit` |
| I1 | `introspection::*::info_returns_during_a_wedged_turn`; `introspection::sim_mode::reads_do_not_change_the_tape` | A B T N G TG, Sim | new (0.9) | console reads: later steps |
| I2 | `introspection_tier1::*::activity_names_the_message_and_turn`; `::*::activity_fields_are_from_one_turn` (reader racing 40,000 turns); unit `introspection::activity::*` | A B T N | new (0.9, step 2b) | `activity_slot_loom` with the fenced kill (step 4); groups not asserted separately (same run loop) |
| I3 | `introspection::*::lifecycle_walks_*` (a destructor held between D and publication); `child_handle_info_after_every_ref_is_dropped`; `introspection_tier1::*::mailbox_counts_every_transition`, the monotonic reader of `activity_fields_are_from_one_turn` | A B T N G TG, Sim | new (0.9) | `paused_sender_after_d` needs a failpoint between push and count |
| I4 | `status::*` (order, every outcome, abandoned requests not run, callback panic contained, no credit, during `stopped()` and destruction, no `metrics` accounting); `seeded::get_status_races_stop`; `Introspection.tla` status invariants; `introspection_trace` replayed by `TraceIntrospection.tla` with seven recorded-trace controls | A N, Sim, Model | new (0.9) | |
| I5 | `status::*::state_is_redacted_*`, `inspect_formats_state`; unit `state_view_*` | A N | new (0.9) | trybuild for `inspect` misuse |
| I7 | `supervision_introspection::tree_rows_and_counts_agree`; `tree_during_restarts` (`#[sim_test]`) | G, Sim | new (0.9) | lock-order stress under nested restart storms |
| I9 | `watchdog_kill` (a wedged turn on every backend and in threads mode killed, `kill_skipped` for a finished turn, kill during `started()`/`stopped()`, over a panic and a self-stop, the runtime drop, links/monitors/supervisor see `Killed`, `kill_after` off by default, per type, in the macro; sim `kill_check_replays`); unit `introspection::kill_tests` (every end consumes the bit, both modes); `activity_slot_loom` (CAS against the end and drop swaps, reads); `Introspection.tla` kill invariants; `watchdog_kill_trace` replayed by `TraceIntrospection.tla` with thirteen recorded-trace controls; unit `kill_tests::eligibility`, `::drop_notice`, `::panic_diagnostics` (a kill's notice after the panic payload is disposed), `link::tests::a_panicking_kill_wake_is_contained`; `wakers::*` (a kill's waker runs outside the sampler lock, off the sampling thread, one notice not holding back another) | A B T N G, Sim, Loom, Model | new (0.9) | DFS `fenced_kill_races_turn_end`; fuzzer `WatchdogCheck` |
| I10 | `crash_reports` (panics in every hook, abnormal self-exit, no report for clean exits, kills and untrapped signals, supervised fields; supervisor reports: terminated, restarted, start failed, intensity, shutdown error) | A N G | new (0.9) | sessions |
| I11 | perf gate (`hotpath.py gate`, against the merge base and the last release); `benches/introspection_overhead.rs` for tier 1's own cost | A N | new (0.9) | `cargo asm` codegen diff not automated |

Bugs found: none. Every gap test passed on the first correct run in both
builds; the two initial `sim_ordering` failures were test errors (a stop
before the burst was dequeued, which D4 discards, and a busy-wait that PCT
starved), fixed in the tests.

**0.9 gap checks** (the three partial rows, whose clauses were waiting on the
0.8 exit-signal work). Each was shown to fail with the code broken on
purpose (local mutations, not committed):

| Id | Check | Mutation it fails under |
|---|---|---|
| L3 | `semantics_gaps::{native,tasks}_partial::stop_reason_precedence_through_cleanup` | a later request replaces the first (`ExitRequest::request` overwrites); a `stopped()` panic keeps the requested reason (`panic` only when none); a `stopped()` panic replaces `Killed` (`panic` ignores the kill); a state destructor panic after D republishes `Panic` (the 0.7 escalation) |
| L7 | `src/tasks/actor/monitor_cleanup_regressions.rs::observer_cancels_its_monitors_before_publishing_its_exit` | the observer's monitors cancelled after `send_replace` (the run loop's guard removed and `ActorCleanup`'s moved last); the existing `stopped_observer_releases_waiter` still passes under it |
| X7 | `semantics_gaps::{native,tasks}_partial::linked_stop_waits_for_the_running_handler_and_discards_the_queue` | an untrapped link notice that does not wake the run loop (also fails `exit_signal_matrix`); queued messages handled after the stop (planted bug 19 in tasks, the same check removed in threads); a pending async turn dropped when the stop arrives |

The L7 check relies on a current-thread runtime running woken tasks in wake
order: the monitor waiter, woken by the cancellation, releases its handle of
the still-running target before the task woken by the publication runs.
Threads mode shares the cleanup (`actor_cleanup.rs`), but its waiters are
threads, so its ordering is checked only through the shared code. Each new
test passed 30 runs in a row (50 for L7); no bug was found.

Citation fixes made by the audit: L2 cited `ready_gate_loom`, which checks the
benchmark scheduler's gate rather than readiness; L1 cited `cross_backend`,
which records `stopped()` only for shutdown order; S1 cited a supervisor
`max_children` test for `thread_group` capacity; the `Coordinator!*Step`
properties live in `CoordinatorInd.tla` (Apalache); T1 named a threads-only
test for tasks. Fixed in PR #255:
`supervision::restart_modes_distinguish_normal_shutdown_and_panic` used
`shutdown()` for its "normal" branch (it now stops with `Normal`, and fails
if a Transient child restarts after `Normal`); `Supervision!TemporaryStartsOnce`
was vacuous in the per-PR `MCSupervision.cfg` (no Temporary child), so the
per-PR `MCSupervisionTemporary.cfg` (a Temporary and a Permanent child) now
checks it, with a `negative_checks.py` mutation that restarts a Temporary
child after a panic and must violate it.

```sh
cargo test --locked -p spawned-concurrency --test semantics_gaps --test sim_ordering
cargo sim-test --locked -p spawned-concurrency --test semantics_gaps --test sim_ordering
```

## Controlled failures, histories and simulations

| Suite | Evidence provided | Limit |
|---|---|---|
| `failure_windows` | Nine deliberately reached lifecycle/request windows across async, blocking, dedicated-thread and synchronous-thread actors; optional `SPAWNED_FAILURE_REPORT` records coverage | A bounded demonitor observation is not exhaustive proof over schedules |
| `request_histories` | Porcupine-style linearizability checking (`spawned_test::linearizability`) of real-actor histories: the append-log worker across four backends (about 50 operations each), and PropEr-style `parallel_commands` programs (sequential prefix, then 2-4 concurrent branches, up to about 1,000 operations with zero-timeout pending requests) against a key-value/queue store actor in tasks (`Async`, `Thread`) and threads modes. Negative controls: corrupted observed histories, and store actors with injected lost-write, stale-read and reorder bugs, caught with and without a tripwire prefix. The old bounded oracle survives only to show the new checker agrees with it on 4,000 generated histories it can decide | One OS/Tokio interleaving per run, not replayed; per-partition search is exponential in the worst case, and an exhausted budget is `Unknown` and fails, not a pass |
| `delivery_simulation` | Enumerate 125 states of a finite cooperative-stop model and replay 500 witnesses across four backends, plus seeded scripts and an audit digest | Controls handler-progress gates, not arbitrary OS/Tokio scheduling, network, clocks or all lifecycle signals |
| `payload_stress` | Unique owned payloads from 128 concurrent producers; verify FIFO delivery or complete destruction on stop | Explicitly bounded payload volume; not a whole-process memory proof |
| `process_failures` (Unix) | Abort or kill an owned subprocess after an actor effect; check process failure does not promise cleanup callbacks or rollback | Temporary marker is not a storage durability acknowledgement |

```sh
cargo test --locked -p spawned-concurrency --test failure_windows --test request_histories --test delivery_simulation --test process_failures
SPAWNED_HISTORY_CASES=128 SPAWNED_HISTORY_SEED=20261106 SPAWNED_LINEARIZABLE_CASES=256 cargo test --locked -p spawned-concurrency --test request_histories -- --nocapture
SPAWNED_SIM_CASES=256 SPAWNED_SIM_SEED=20261106 cargo test --locked -p spawned-concurrency --test delivery_simulation -- --nocapture
SPAWNED_STRESS_PRODUCERS=128 SPAWNED_STRESS_MESSAGES=256 SPAWNED_STRESS_PAYLOAD=1024 cargo test --locked -p spawned-concurrency --test payload_stress -- --ignored --nocapture
```

A timeout, dropped caller or closed reply after dispatch has an **unknown
effect outcome**. The history oracle explores both effect/no-effect possibilities
without pretending the caller timeout ended the operation. A proven enqueue
rejection permits no effect. Normal successful replies require their matching
effect; the checker never treats ambiguous operations as acknowledged success.
No automatic retry or exactly-once guarantee is introduced.

The isolated Linux reliability campaign (closed-loop requests, actor graphs,
offered load, churn) and its runner were removed with the benchmark
experiments; they are at `bf59ace0`, and the
[recorded campaign](https://github.com/lambdaclass/spawned/blob/efba24340a01df82f872ec422b9dbaf48f897b04/legacy/research/reliability/2026-11-06/README.md)
is archived. No throughput threshold is enforced in shared CI.

The suite generates 2–8 worker actors and an observer, with sequences of sends,
requests, and dropped reply receivers. Every generated scenario runs on Tokio
async, Tokio blocking-pool, dedicated-thread, and synchronous-thread backends.
It then races monitor registration and requests against clean shutdown or a
handler panic. The fixed regression case exercises every termination mode.

## Contract checked

- A request fence observes every earlier message from the same sender in order,
  exactly once. Dropping a reply receiver does not cancel queued work.
- A request racing shutdown returns its matching reply, `ActorStopped` or
  `NoProc`.
  Accepted sends alone do not guarantee execution across termination.
- Termination resolves within a five-second test watchdog. Post-exit requests
  return `NoProc`.
- Each uncancelled monitor observes the matching exit reason, including when
  registration races termination. Unknown or duplicate observed notifications
  fail the test. Clean shutdown and injected handler panic remain distinct.

The reference model is the per-actor sequence of submitted message IDs. During
shutdown it permits the final racing message to execute or be discarded; a
successful reply requires execution. It does not impose cross-sender ordering.

## Replay and shrinking

Proptest prints and shrinks failing inputs and persists failure seeds alongside
this integration test (`actor_scenarios.proptest-regressions`). Retain that file
and the test output; commit useful regressions. A minimized input can also be
added as a fixed `scenario(...)` invocation in `lifecycle_race_regression`.

Run a larger campaign:

```sh
PROPTEST_CASES=1000 cargo test -p spawned-concurrency --test actor_scenarios
```

Set `PROPTEST_RNG_SEED` to a reported seed to regenerate a campaign. A seed
reproduces input generation, **not the operating system or Tokio schedule**.
Repeat a minimized case to investigate scheduling-dependent failures. Nightly
CI retains regression files on failure and has an outer job timeout to catch
hangs that prevent an in-process watchdog from making progress.

### Seeds and decision tapes under `--cfg spawned_sim`

`RUSTFLAGS="--cfg spawned_sim --cfg tokio_unstable"` runs async tests on the
deterministic simulator in `spawned_rt::tasks::sim` (one thread, seeded choice
of the next ready task, virtual time). `tokio_unstable` is required: the
simulator seeds Tokio's thread-local RNG (`select!` branch order, `watch`
waiter shards) per run, and Tokio only exposes that seed under its own cfg; a
build with `spawned_sim` alone fails with a `compile_error!`.

In this repository `cargo sim-test` (an alias in `.cargo/config.toml`) is
`cargo test` with those flags and the `sim` profile, a copy of `dev` whose
artifacts live in `target/sim`, so a simulator build does not evict the
normal one (a `RUSTFLAGS` environment variable overrides the alias's flags):

```sh
cargo sim-test -p spawned-concurrency --test exit_signals_sim
SPAWNED_SIM_SEED=3 cargo sim-test -p spawned-capability-examples --test deterministic_simulation
```

The flags stay cfgs rather than a Cargo feature: `spawned-sim-libc`
replaces the libc clock and entropy, and a feature enabled by any crate in a
graph is enabled for all of them, so a test-only feature could reach a
production build. A user crate copies the alias and adds
`[profile.sim] inherits = "dev"` to its workspace `Cargo.toml`.

Tests written with `#[spawned_concurrency::sim_test]` (re-exported from
`spawned-macros`; the expansion goes through
`spawned_concurrency::__private`, so the test crate needs no direct
`spawned-rt` dependency, and `crate = path` names a renamed
`spawned-concurrency`), or with the plain function
`spawned_rt::tasks::sim_test`, run once on Tokio in normal builds and over
seeds `0..SPAWNED_SIM_SEEDS` (default 8) under the cfg.
`#[sim_test(sim_only)]` compiles the test only under the cfg (the cfg is
evaluated inside `spawned-concurrency`, so the calling crate needs no
`#[cfg(spawned_sim)]` and no `unexpected_cfgs` entry): for a test that only
makes sense there, such as hours of virtual time or a `#[should_panic]`
check that the explorer finds a race Tokio only hits now and then. Outside
the cfg its body is not compiled, so imports it alone uses belong inside the
body. A failure prints the
seed, a `SPAWNED_SIM_SEED=n` replay command (carrying `SPAWNED_SIM_SPIN`,
`SPAWNED_SIM_MAX_STEPS`, `SPAWNED_SIM_FAIR_AFTER` and
`SPAWNED_SIM_TURN_BUDGET` if they were set), and the path of a decision tape
with a `SPAWNED_SIM_TAPE=path` replay command. The tape records the seed, the
spin limit and every pick and clock jump. Tapes replay by task id, so they
survive changes in random-number consumption. Replay is strict: clock jumps
come from the tape, and a pick whose task is not ready, a tape that runs out,
or decisions left over (also after a failure, and for a bare
`Runtime::replay`) fail the run as `replay diverged` rather than running a
different schedule. Each clock jump must stay between the current time and
the earliest pending timer (and equal that timer when nothing is ready), and
each canonical pick is checked against the task id the tape recorded. The harness also writes a `.min.tape` shrunk toward the
canonical schedule (`SPAWNED_SIM_SHRINK=0` disables shrinking); the shrinker
guides candidates permissively but keeps one only if its recorded tape fails
the same way under strict replay. Library time (restart windows, backoff
jitter seeding, shutdown deadlines, metrics) reads `spawned_rt::time`, which is
virtual under the cfg.

**Actor turn budget (rank 8b).** Under the cfg, a run fails when one actor
turn runs longer than `SPAWNED_SIM_TURN_BUDGET` milliseconds of wall-clock
time inside a single poll (default 250; `0` disables the check;
`sim::set_turn_budget` / `Runtime::set_turn_budget` set it per run). That is
a handler that blocks the thread (`std::thread::sleep`, a blocking lock or
I/O call) or computes in a loop with no `.await`: on Tokio it holds a worker
and every actor queued behind it; on the BEAM the scheduler would have
preempted it. The failure names the actor and the message type, prints the
measured time on stderr, and carries the usual seed and tape replay lines:

```text
spawned_sim: turn over budget: actor `sim_turn_budget::Worker` handling
`sim_turn_budget::Nap` ran for more than 250 ms in one poll without yielding
(a blocking call or a loop with no .await stalls every actor on its worker;
SPAWNED_SIM_TURN_BUDGET=ms sets the budget, 0 disables it)
```

The budget is wall-clock time, so a loaded machine can push a turn over it
once (determinism D10). A run that fails only because of an overrun is
therefore run again with the same seed, tape script and exploration plan,
which take the same decisions until one of the two runs stops. If the replay
goes over the budget too, the run fails as above, with `(confirmed: the
replay of the same run went over the budget too)` added, or, when the replay
overran on a different turn, with both failures. If the replay stays within
the budget, the replay's outcome is the run's and stderr gets a warning with
the seed and the first failure. With `SPAWNED_SIM_TAPE_DIR` set, both tapes
are written there: the first run's, cut short by the overrun, for
inspection (a strict replay of it diverges where the pause does not recur),
and the replay's, which the warning's replay line points at; otherwise the
warning gives only the first run's length and the seed to rerun. Only a run
whose sole failure is the overrun is confirmed: a panic while cleaning up
the stopped run (a destructor or waker the teardown drops) fails it
outright. A handler that really
blocks overruns every time, so it is still caught; a machine that stays
overloaded for both runs can still fail one.
`SPAWNED_SIM_TURN_BUDGET_CONFIRM=0` fails on the first overrun
(`sim::set_turn_budget_confirm` overrides it for runs started from one
thread). The replay executes the test body a second time, so side effects
outside the simulated world (files, ports, statics) happen twice. The
shrinker's candidate runs are confirmed the same way, so shrinking a
genuinely blocking handler takes about twice as long; the replays count
against `SPAWNED_SIM_SHRINK`'s budget, and a candidate with no run left for
one is not confirmed. The poll watchdog is
not confirmed this way: a poll that never returns cannot be replayed.

The actor dispatch loop marks each turn (a `#[cfg(spawned_sim)]` guard in
`tasks/actor/lifecycle.rs`); the executor times only the stretches of a poll that run
inside a turn and keeps the turn of a task suspended at an `.await`, so a
poll that handles several messages charges each turn separately and the
budget applies to each stretch between awaits, not to the whole turn. A
handler that awaits (including long virtual sleeps) never trips it. Only
`Handler::handle` turns are timed, not `started`/`stopped` or plain tasks.

Why wall-clock time, given that the rest of the simulator is deterministic:
one thread cannot preempt a poll, so a blocking or spinning section can only
be measured after it returns, and nothing a poll does is countable without
instrumenting user code (the BEAM counts reductions; Rust has no equivalent).
The deterministic alternatives miss the problem: counting polls of a turn
that keeps waking itself (it yields every time, so it starves no one beyond
what the seeded scheduler already explores; the spin limit and
`SPAWNED_SIM_MAX_STEPS` already bound it), or counting how many scheduling
steps other ready tasks wait (each step is one poll, so a blocking poll is a
single step). Timing never changes a schedule: it only decides whether the
run fails. What it measures is a property of the code, so the default is
generous (thousands of times Tokio's guidance of 10 to 100 µs between
awaits, 25 times the old 10 ms debug-build `WarnOnBlocking` warning, which the watchdog replaced) and a failing seed or tape
reproduces it; an overloaded machine or a debugger pause can still trip it,
in which case raise the budget. The production-side check for the same
handlers is the stall watchdog (rank 8, `introspection` feature, D1),
cooperative budgets are rank 8a.

Other `#[test]`s in a simulated binary that build a runtime with
`spawned_rt::tasks::Runtime::new()` run on the simulator too, but only with
seed 0 (or `SPAWNED_SIM_SEED`); they are not seed sweeps.

**Wall clock, entropy, blocking work and timers (determinism D1-D3).**
Real code reads the clock and the OS entropy source directly, offloads
synchronous work with `spawn_blocking`, and uses Tokio's timers. Under the cfg:

- *D1, clock and entropy.* The `spawned-sim-libc` crate (compiled only under
  `--cfg spawned_sim`; the one place with unsafe code, so `spawned-rt` and
  the other crates stay `#![forbid(unsafe_code)]` in every build) defines
  `clock_gettime`, `gettimeofday`, `getrandom`, `getentropy`, on Linux the
  `syscall` entry for `SYS_getrandom` and on macOS `CCRandomGenerateBytes`,
  madsim's technique. The test binary's references (std, `rand`, `chrono`)
  bind to them at link time; each asks the simulator and otherwise calls libc
  through `dlsym(RTLD_NEXT)`. While a world runs on the thread (inside its
  `block_on`), `std::time::Instant::now()` reads `sim::VIRTUAL_BOOT` (one day)
  plus virtual time and `SystemTime::now()` reads `sim::VIRTUAL_EPOCH`
  (2000-01-01T00:00:00Z) plus virtual time. On any thread that has a world,
  entropy reads (`HashMap`/`HashSet` keys, `rand::thread_rng`, `OsRng`,
  `getrandom`) return bytes from a stream seeded by the world's seed, separate
  from the scheduling generator. Every other thread, and the simulator's own
  watchdog and turn budget (`sim::wall_now()`), read the real clock. Each
  harness run gets a fresh OS thread, so state std and `rand` seed once per
  thread is seeded inside the run: a seed in a sweep, the same seed alone, a
  tape replay and a separate process observe the same values
  (`rt/tests/sim_determinism.rs`). This is why `sim_test`, `run_once` and
  `explore` bodies must be `Sync`. Interposition works on Linux with glibc
  (the CI target; the `syscall` entry on x86_64 and aarch64) and macOS;
  `sim::INTERPOSED` says whether it is active.
- *Strict mode.* `SPAWNED_SIM_STRICT=1` (or `sim::set_strict(true)`) turns a
  direct clock or entropy read on the simulated thread into a failure, the
  way a direct `tokio::spawn` fails today, with the caller's frames:

  ```text
  spawned_sim: determinism leak: clock_gettime(CLOCK_REALTIME) on the simulated
  thread (SPAWNED_SIM_STRICT=1): a direct wall-clock or OS-entropy read
  (Instant::now, SystemTime::now, thread_rng, OsRng, getrandom); read time through
  spawned_rt::time::Instant and draw randomness from a generator seeded by the
  test. Caller:
    13: <std::time::SystemTime>::now
    14: my_crate::reads_the_wall_clock
  ```

  `HashMap` key generation (std asks with `GRND_INSECURE`) is never
  reported, nor are Tokio's own runtime-metrics reads. Log timestamps
  (`tracing-subscriber`'s default formatter) are wall-clock reads; use
  `without_time()` under strict mode. Strict mode needs the interposers.
- *D2, blocking work.* `spawned_rt::tasks::spawn_blocking` (and
  `Handle::spawn_blocking`, `JoinSet::spawn_blocking`, actor
  `spawn_blocking_helper`s) runs its closure inline as the single poll of a
  new simulated task: the seed decides when it runs, and nothing else in the
  world runs while it does. It is **not concurrent** under the simulator. A
  closure that waits for async work in the same world cannot finish on one
  thread; a nested `block_on` fails the run (so does a `Backend::Blocking`
  actor), and a closure that blocks otherwise trips the poll watchdog.
  `block_in_place` calls its closure.
- *D3, timers and task sets.* `spawned_rt::tasks` has `sleep_until`,
  `interval` / `interval_at` (`Interval`, `MissedTickBehavior`; Tokio's
  semantics: the first tick is immediate, `Burst` by default) and `JoinSet`
  (`spawn`, `spawn_blocking`, `join_next`, `try_join_next`, `abort_all`,
  `shutdown`, `join_all`, `AbortHandle`), virtual under the simulator and
  Tokio's otherwise. A simulated `JoinSet::join_next` returns, among tasks
  that finished since the last call, the one with the smallest task id. A
  direct `tokio::time` timer (Tokio's "timers are disabled" panic) fails the
  run, even from a task nobody joins, with:

  ```text
  spawned_sim: direct tokio::time call (sleep, sleep_until, timeout or interval)
  under the simulator: Tokio's timers do not run on virtual time; use
  spawned_rt::tasks::{sleep, sleep_until, timeout, interval} (virtual under
  spawned_sim, Tokio otherwise)
  ```

The simulated `JoinSet` covers `spawn`, `spawn_blocking`, `join_next`,
`join_next_with_id`, `try_join_next`, `abort_all`, `detach_all`, `shutdown`,
`join_all` and a cloneable `AbortHandle`; Tokio's `spawn_local`/`spawn_on` and
`JoinError::id` have no simulated version, and the simulated `Sleep` is
`Unpin` where Tokio's is not, so pin a sleep before selecting on it by
reference. Code that sticks to the common surface compiles in both builds.

Simulator environment variables (all read under the cfg only):

| Variable | Effect |
|---|---|
| `SPAWNED_SIM_SEED=n` | run only seed `n` |
| `SPAWNED_SIM_SEEDS=n` | run seeds `0..n` (default 8) |
| `SPAWNED_SIM_TAPE=path` | replay a decision tape |
| `SPAWNED_SIM_TAPE_DIR=dir` | where failing tapes go (default `$TMPDIR/spawned-sim`) |
| `SPAWNED_SIM_SHRINK=n` | shrinker run budget (default 200, 0 = off) |
| `SPAWNED_SIM_STRATEGY=s`, `SPAWNED_SIM_ITERATIONS=n`, `SPAWNED_SIM_FAIR_AFTER=n` | exploration (below) |
| `SPAWNED_SIM_SPIN=n` | busy polls before the clock creeps 1 ms (default 10,000) |
| `SPAWNED_SIM_MAX_STEPS=n` | livelock guard (default 10 million polls) |
| `SPAWNED_SIM_POLL_TIMEOUT=s` | wall-clock poll watchdog (default 60, 0 = off) |
| `SPAWNED_SIM_TURN_BUDGET=ms` | wall-clock budget of one actor turn (default 250, 0 = off) |
| `SPAWNED_SIM_TURN_BUDGET_CONFIRM=0` | fail on the first turn overrun instead of confirming it by a replay (D10) |
| `SPAWNED_SIM_STRICT=1` | a direct clock or entropy read fails the run (D1) |

**What the simulator does not model.** Determinism and replay hold only within
these limits:

- Everything a task does inside one poll is atomic: there is no OS preemption
  between two statements without an `.await`, and no weak-memory reordering.
  Races that need one (the PR #209 readiness/gate race) are invisible.
- Tokio's cooperative budget is emulated (each poll runs inside a per-run
  Tokio context, so a task is forced to yield after 128 ready channel
  operations, as on Tokio), but Tokio's timer, I/O and blocking pools are not:
  a direct `tokio::spawn` or `tokio::task::spawn_blocking` fails the run, and
  a direct `tokio::time` timer fails it with a message naming the
  `spawned_rt::tasks` replacement.
- Timers fire only when no task is ready, or after `SPAWNED_SIM_SPIN` busy
  polls (default 10,000) when the clock creeps by 1 ms; every 100 creeps
  without an idle moment that threshold halves, down to one poll per
  millisecond. A real clock would fire timers at wall-clock moments in the
  middle of busy work, at a rate unrelated to poll counts.
- One thread: Thread, Blocking, native and pinned placements and dedicated
  runtimes do not run (a Blocking-backend actor fails the run), and
  `spawned_rt::tasks::spawn_blocking` runs inline as one atomic step, never
  concurrently. Native actor creation and message/request admission from a
  simulated world fail explicitly instead of mixing real and virtual deadline
  ticks. Native tests wholly outside a world still use real time. A poll with
  no await point that never returns trips a wall-clock watchdog (`SPAWNED_SIM_POLL_TIMEOUT`,
  default 60 s) that aborts the process; one that returns after more than
  `SPAWNED_SIM_TURN_BUDGET` (250 ms) inside an actor turn fails the run if
  a replay of the same run overruns too (D10).
- Create the simulated `Runtime` before starting actors, preferably with
  `Runtime::with_seed`. Setup before `block_on` then uses that runtime's
  ambient world. Starting actors before *any* runtime creates an ambient
  world, as `spawn` does: attach it with `Runtime::new`, drive it and drop the
  runtime to drain its pending tasks. `Runtime::with_seed` starts a different
  world and does not drain a previous unowned ambient one. Without that
  explicit runtime lifecycle, pending actor tasks stay allocated; dropping
  actor references or exiting their setup thread does not drain the world.
  A registry held outside a dropped runtime can retain empty world metadata,
  but the runtime drop still destroys pending task payloads and timers.
- `std::thread`, Tokio I/O, and wall-clock and entropy reads the
  interposers cannot see (targets other than Linux/glibc and macOS,
  `getrandom` found with `dlsym` as the `getrandom` crate 0.3+ does on Linux,
  raw syscalls) are outside its control. A blocking wait with a timeout on
  the simulated thread (`Condvar::wait_timeout`, `park_timeout`,
  `recv_timeout`) computes its kernel deadline from virtual time: it can
  return at once or stall until the poll watchdog fires. Blocking the
  simulated thread is outside the model either way.
- Remaining nondeterminism between runs in one process: ids (actor, monitor,
  link edge, admission, system, reply registry, trace, job and
  disposal numbers) come from the world's own counters, starting at 1, only
  while the world is the only one alive in the process (D5; one test per
  process, `--test-threads 1`, or a `sim_test` seed sweep). A world created
  while another is alive (libtest's parallel test threads) and a thread with
  no world draw from the process-global counters, offset by
  `sim::SHARED_IDS` (2^32) so they never collide with a world's ids:
  their order within a run is fixed, their values depend on what else runs.
  `sim::ids_are_per_world()` says which applies. Ids are unique within a
  world and among worlds alive together, not across worlds run one after
  another: an id kept past its world may name an actor of a later world.
  Name-registration generations stay process-global, so a guard kept past
  its world never removes a later world's registration. The name registry,
  failpoint configuration and their counters are process-global state
  shared by every world. `spawned_rt::time::Instant` read on a thread
  with no live simulation falls back to wall-clock time. The poll watchdog is
  wall-clock based: a debugger pause or an overloaded machine can trip it
  (it only ever aborts, never changes a schedule); `SPAWNED_SIM_POLL_TIMEOUT=0`
  disables it. The actor turn budget is wall-clock based too, but an overrun
  fails the run only if a replay of the same run overruns again (D10), so a
  one-off pause does not; a machine overloaded for both runs still can, and
  `SPAWNED_SIM_TURN_BUDGET=0` disables the check. `registry::registered()` returns names sorted, so its order
  does not depend on the hash map's random state, and `PendingReplies::drain`
  follows insertion order (#261). `FailScenario::setup()` without
  `SPAWNED_FAILPOINTS_SEED` seeds from the world's entropy stream under the
  cfg (D5), so a same-seed rerun arms the same failpoint sequence.
  The harness's panic-output filter installs one process-wide panic hook.

Excluded under the cfg (compiled out with `#[cfg(not(spawned_sim))]`, so not
simulated at all): tests that need OS threads or a real Tokio runtime, in
`actor_scenarios`, `backend_resource_limits`, `canary_feedback`,
`cancellation_safety`, `cross_backend` (non-async placements and the fan-out
and monitor workloads), `dedicated_runtime`, `delivery_simulation`,
`execution_groups`, `execution_profiles`, `failure_windows`, `leaks`,
`mailbox_drop_panic`, `nested_supervision`, `otp_exit_signals` (whole file;
`exit_signals_sim` explores its orderings), `panic_safety`,
`process_failures`, `protocol_compile`, `request_histories`,
`resource_cleanup`, `semantics_gaps` (its `tasks` and `tasks_contract` modules), `shutdown_publication`, `stack_budget`, `start_races` (all but `a_huge_init_timeout_is_no_timeout`), `startup_admission`,
`supervision_strategies` and `supervision`. `leaks` replaces its excluded
async checks with a `sim_leaks` module (actor, cycle, timer, monitor-waiter,
system-actor and helper releases, counted from the simulator's task table over
8 seeds), and `cross_backend` runs each async placement over 4 simulated seeds
and compares all of them. The `testing` crate's kits and the
threads-mode tests run their native threads unsimulated even in a simulator
build.

```sh
cargo sim-test -p spawned-concurrency --test supervision --test sim
```

`deferred_sim` explores deferred-reply and job races with PCT (`d=3`) and
bounded DFS (`bound=3`), 300 runs each: a stored token's reply against its
deadline, the owner's stop and the caller dropping its receiver (the caller
sees `Ok` exactly when the reply reports `Delivered`); keyed replacement
against the old job's completion (no result of a replaced job after its
replacement starts); emits against the terminal message and a cancel. Planted
bugs (no cancel fence at dispatch; a late reply reported `Delivered`) are
found within the first runs.

```sh
cargo sim-test -p spawned-concurrency --test deferred_sim --test deferred_replies --test deferred_jobs
```

`exit_signals_sim` explores the exit-signal orderings with PCT (`d=3`, 1,000
runs) and bounded DFS (`bound=3`, `depth=300`, up to 300 runs for each of
input seeds 0-11): a kill against an administrative stop's slow `stopped()`
(skipped before it begins, finishes during it, ignored after the death point;
a monitor sees the same reason), a late untrapped signal against the death
point (replaces the reason before it; link and monitor agree), a `link` +
`monitor` or `try_link` against the target's death (one notice each, the real
reason or `NoProc`, the same for both registrations of one turn), `unlink` +
`demonitor` against delivery (nothing after a marker sent right after the
fence), a supervisor's shutdown against a trapping child's queued messages
(handled in order, `exit_pending` monotone, `stopped()` runs, no
`exit_received`), and a ready child's kill against the tree's initial commit
(start succeeds, one restart, after the slow sibling is ready). Each test
counts the outcomes its assertions distinguish and every one is reached. The
DFS searches are exhausted for every seed of the four single-actor workloads
and for 10 of 12 seeds of the supervisor shutdown one; the startup workload
reaches its 300-run budget for every seed. Planted
bugs (a late signal ignored, a kill that does not skip `stopped()`, a monitor
that ignores the death point) are found in the first run.

```sh
cargo sim-test -p spawned-concurrency --test exit_signals_sim -- --nocapture
```

`start_sim` has the unified start's races (design 16.3): the 14 races of the
16.1 matrix's Sim column that the simulator can interleave. Each runs under
PCT at depths 1, 2 and 3 (150 runs each) and under bounded DFS (`bound=2`,
300 runs), and asserts the guarantee its row names against the `Start.tla`
properties:

- the commit against `whereis` and competing admissions;
- a ready commit against a post-ready death;
- group shutdown during a start;
- held signals against the decision precedence;
- a trapping child's parent exiting during `started()`;
- the continuation against a peer's send;
- a child dying in `started()` against the commit;
- the parent stopping during the child's `started()`;
- a failure against the answer;
- an abandoned wait against publication;
- a stuck parent against the scope deadline;
- the init timer against a ready commit;
- the parent's shutdown against the child's start;
- concurrent named starts;
- the cancelled init timer's task running late, after a busy task made the
  clock creep past the instant (`late_timer_task_after_a_ready_commit`,
  100 PCT and 40 DFS runs, as each run spins 12,000 polls).

Each fails under the planted patch its doc comment names ("Planted-bug
sensitivity" below).

Two 16.1 races are not here, because the simulator cannot split them.
`retry_never_overlaps_old_drop` and `kill_races_d_after_failed_init` fall
inside one poll of the child's task. That poll holds the death point D, the
state's destruction, the release of the name and slot, publication, and a
non-ready decision. `start_races` covers them on real threads, with a
barrier, a slow destructor or a hung one. It also covers the registry's
check-and-insert, which is one call. The unit test
`link::tests::reason_precedence_until_death` checks that the reason is
frozen at the decision.

```sh
cargo sim-test -p spawned-concurrency --test start_sim
```

### Simulated suites in CI

The `sim` job in `.github/workflows/ci.yml` builds with the cfg and runs
every integration test of `spawned-concurrency` and `spawned-rt`, plus
`spawned-rt`'s unit tests (the executor itself) and the example test
`examples/capabilities/tests/deterministic_simulation.rs` (a separate step), through
`scripts/run-sim-tests.py`: one test per process (`--exact`), four processes
at a time, each killed after 120 s, so one wedged schedule fails that test
instead of hanging the binary. Failing seeds leave their decision tapes in the
`sim-tapes` artifact. The run takes under a minute after the build; the
seed counts are the defaults (8 per `sim_test`, 200 for the `sim.rs`
sweeps, 64 for the `supervision_races` sweep, which also asserts that some
seed reached its window). This run compiles lifecycle recording out; the
simulated trace suites built with `lifecycle-trace,failpoints` run in the
`sim-rerun` job ([Same-seed reruns (S2)](#same-seed-reruns-s2)), whose first
run is each of those binaries in one process over seeds 0-7: a test can
wrongly assume what its trace shows (`trace_unpublished_generation_killed_or_stuck`
failed seed 2 that way, #342). Larger sweeps (`SPAWNED_SIM_SEEDS`, `SPAWNED_SIM_ITERATIONS`, the
ignored `explore_budget_table`) stay manual. Same run locally:

```sh
RUSTFLAGS="--cfg spawned_sim --cfg tokio_unstable" CARGO_TARGET_DIR=target/sim-suites \
  python3 scripts/run-sim-tests.py -p spawned-concurrency -p spawned-rt:lib --jobs 4 --timeout 120
```

`spawned-concurrency`'s own unit tests (`--lib`) are not simulated suites:
many build real multi-thread runtimes, Blocking or Thread backends, or drop
runtimes mid-run, which the simulator does not model, and none is a
`sim_test`. Under the cfg every runtime is the simulated executor, so a
`#[tokio::test]` that starts actors parks on real Tokio while its actors wait
in an executor nothing drives: built with the cfg, 45 of the 244 tests hang
or fail by design (measured 2026-11). The one unit test that is meaningful
there (`reply::registry::tests::deadline_service_*`) runs as its own CI step.
A unit test that must wait on actors from a runtime it entered drives that
runtime (`rt.block_on(test_wait::wait_for_async(..))`), never a blocking
`test_wait::wait_for`: under the cfg that thread's clock is virtual and
frozen, so a blocking poll never sees the effect or its deadline.

### Same-seed reruns (S2)

The `sim-rerun` job in `.github/workflows/ci.yml` checks that a simulated
world depends only on its seed (determinism D5). `scripts/check-sim-rerun.py`
builds the simulated lifecycle-trace suites (`supervision_trace`,
`cohort_trace`, `tree_trace`, `coordinator_trace`, `nested_supervision`) with
the cfg and `--features lifecycle-trace,failpoints`, and runs them twice:

1. each binary in one process, its tests one after another (`--test-threads
   1`), every `sim_test` over its default seeds 0-7, so the trace a test
   writes comes from seed 7's world, run after every earlier test and seed of
   the binary;
2. each test in a process of its own with `SPAWNED_SIM_SEED=7`: the same
   world, run first in a fresh process.

The two trace directories must be byte-identical (51 traces). Before D5 they
were not: the tree traces carry supervisor trace ids, which came from a
process-global counter (`root: 86` in the first run, `root: 2` in the
second). The supervision, cohort and coordinator traces carry no ids; they
check that nothing else (clock, entropy, an unordered walk) leaks into a
run. Planting a process-global counter back (`TraceId::next` as a plain
`fetch_add`) fails the check on both tree traces. Both runs take about 10 s
after the build (four processes at a time, as in CI).
The first run is also the simulated trace suites' only run with
lifecycle-trace (the `sim` job compiles recording out). The `#[tokio::test]` trace binaries (`lifecycle_trace`,
`reply_trace`, `job_trace`, `coverage_trace`, `disposal_trace`) are not
simulated suites and hang or fail under the cfg; `start_trace` and
`introspection_trace` are compiled out there. Same run locally:

```sh
RUSTFLAGS="--cfg spawned_sim --cfg tokio_unstable" CARGO_TARGET_DIR=target/sim-rerun \
  python3 scripts/check-sim-rerun.py --jobs 4 --timeout 120 \
    --test supervision_trace --test cohort_trace --test tree_trace \
    --test coordinator_trace --test nested_supervision \
    --no-traces nested_supervision
```

Each suite writes to a directory of its own in each run, and each must list
at least one test and write at least one trace (`--no-traces TARGET` exempts
a suite that records none: `nested_supervision` only runs its tests), so a suite that stops running or recording fails
the check rather than leaving the comparison. The script refuses
`SPAWNED_SIM_SEED`, `SPAWNED_SIM_TAPE`, `SPAWNED_SIM_ITERATIONS`,
`SPAWNED_SIM_STRATEGY` and `SPAWNED_SIM_SHRINK`, which would run a different
world in one of the runs; `SPAWNED_SIM_SEEDS` sets the sweep of both. A
failing seed's decision tape is uploaded as the `sim-rerun-tapes` artifact.
`--out DIR` keeps both runs' traces; on a difference the script prints the
first lines of each differing file's diff.

### Reaching the race (`sometimes`)

A race test that never reaches its race passes. `sometimes(condition, "label")`
(`spawned_concurrency::sometimes`) states that a condition must hold in at
least one run of the sweep, where `assert!` states that it holds in every run:

```rust
#[spawned_concurrency::sim_test(explore = "pct:d=3", iterations = 200)]
async fn kill_races_startup() {
    // ...
    sometimes(kill < ready, "killed during startup");
    sometimes(kill > ready, "killed after startup");
}
```

If every run passes but a label held in none, the test fails and names it. A
call no run reaches records nothing, so evaluate labels at the end of the body,
or declare those inside a branch or a handler:
`#[sim_test(sometimes = ["label"])]`. Labels are printed but not enforced when
`SPAWNED_SIM_SEED`, `SPAWNED_SIM_SEEDS`, `SPAWNED_SIM_STRATEGY` or
`SPAWNED_SIM_ITERATIONS` makes the strategy, first seed or number of runs
differ from the test's own (a variable the strategy ignores, or one equal to
the default, keeps them enforced); a tape replay, a Tokio run and a
thread outside the simulated world ignore them. Tests that call
`sim::explore` directly read `Report::sometimes` (runs per label) and
`Report::never`.

`exit_signals_sim` and `deferred_sim` require every ordering their assertions
distinguish. `start_sim` does not use it: each of its races has a planted bug
that fails only if the race is reached. `sim_explore` checks `sometimes`
itself, including a test that fails once its race window is removed.

### Exploration strategies (`sim::explore`)

The random walk can be swapped for a systematic strategy with
`SPAWNED_SIM_STRATEGY` or `#[sim_test(explore = "...", iterations = N)]`
(`SPAWNED_SIM_ITERATIONS` overrides the budget; default 8 runs for random, 100
otherwise):

| Strategy | What it does |
|---|---|
| `random` | Seeded uniform choice among ready tasks, by rank of task id. |
| `pct:d=3[,k=N][,fair=N]` | PCT (Burckhardt et al. 2010) with a poll as the step: random task priorities (drawn in task-id order) and `d - 1` change points `k_1..k_{d-1}` over an estimated run length `k` in polls (default: the longest run so far). The task that runs poll `k_i` then drops to priority `i`, independently of where `k_i` falls in time, as in the paper; a unit test checks this against an independent implementation of the paper's algorithm, with blocking and re-enabled tasks. One seed per run. |
| `dfs:bound=2[,depth=N][,fair=N]` | Stateless depth-first enumeration of every schedule with at most `bound` delays, where a delay permanently demotes the task about to run and zero delays is the canonical schedule. Under `SPAWNED_SIM_SEED=n` every schedule gets input seed `n`. Reports whether the bounded space was exhausted and whether it was truncated. |

Every strategy records into the same decision tape, so a failure replays with
`SPAWNED_SIM_TAPE` and shrinks like a random-walk failure; PCT also prints a
`SPAWNED_SIM_STRATEGY=pct:d=..,k=..,fair=.. SPAWNED_SIM_SEED=n` command with
`k` and the fairness cutoff filled in (rerunning a PCT seed without `k` uses a
different estimate and is a different run). After `SPAWNED_SIM_FAIR_AFTER`
polls (default 20,000, or `fair=N` in the strategy) PCT and DFS runs switch to
a fair rule (least recently polled ready task) so spin-waits cannot starve.
Polls after that cutoff, and DFS polls past `depth`, are not choice points: a
DFS run that had alternatives there reports the space as *truncated*, and the
harness then says "exhausted up to the depth/fairness cutoff" instead of
"exhausted". A DFS run whose recorded prefix does not replay (a body that is
not deterministic under the simulator) fails the test.

No probability bound is claimed for PCT. The paper's `1/(n·k^(d-1))` needs
`k` to bound the steps of every execution and a bug of depth `d` in the
paper's sense; here `k` is an estimate (early runs can underestimate it),
polls after the fairness cutoff are not PCT steps, and a poll is coarser than
the paper's step. That `pct:d=2` or `dfs:bound=1` finds a bug does not
establish its depth either. The counts below are measurements on these
workloads.

There is no partial-order or sleep-set reduction: the executor sees wakers,
not which shared state a poll touches, so DFS counts schedules that differ only
in independent steps. Mailbox delivery has no separate choice point: `send`
enqueues inside the sender's poll, so the order of messages from different
senders at one mailbox is the order of the senders' polls, which the strategies
already choose; per-sender FIFO is never broken.

`concurrency/tests/sim_explore.rs` holds planted ordering bugs between real
actors (lost updates through a store actor's get-then-set, logged by the
store) and the PR #204 never-started-child race. Each planted bug fails with
its own message, and the tests check that message, so a deadlock or unrelated
panic does not count as finding it. Every write is `read + 1` from 0, so all
writes being 1 means every read came before every write: the two-worker bug
needs both reads before either write, and the three-worker bug needs all three
reads before any write (a final value of 1 alone does not:
`A:Get(0) B:Get(0) A:Set(1) C:Get(1) C:Set(2) B:Set(1)`).
`depth3_bug_requires_all_reads_before_any_write` checks that equivalence over
every schedule with at most 3 delays of a smaller instance (1,038 schedules)
and 2,000 PCT runs of the real one. The PR #204 `Stopped` outcome, closed by PR #209, must not be found;
reaching `Failed` is checked only as a sanity check that each strategy drives
the failed placement (the canonical schedule already does), not as evidence
about rare races. Runs to the first failure (release build; hit rate over
10,000 runs in parentheses):

| Bug | random | `pct:d=2` | `pct:d=3` | `dfs:bound=1` | `dfs:bound=2` | `dfs:bound=3` |
|---|---|---|---|---|---|---|
| Both of two workers read before either writes (one worker 12 polls behind) | 384 (0.33%) | 2 (23%) | 8 (17%) | 5 | 51 | 95 |
| All three workers read before any writes (noise 0/12/24) | not found in 100,000 (0%) | 21 (9.7%) | 12 (4.3%) | 24 | 693 | 6,656 |
| PR #204: never-started child ends `Stopped` | not found in 100,000 (0%) | not found in 100,000 (0%) | not found in 100,000 (0%) | exhausted (14) | exhausted (151) | exhausted (1,148) |

Hit rates use `k` fixed at the longest run seen by the first-failure search.
One demotion of the quick worker after its read already reaches the
three-worker ordering (`dfs:bound=1` finds it), so the row says nothing about
a "depth 3" bug. Since PR #209 a failed initial placement finishes every
never-started child as `Failed`, so `Stopped` is unreachable: DFS exhausts
each bounded space without finding it. Deeper DFS bounds find a bug later
because depth-first order tries late delays first. The table was re-measured
after the second review round (PCT now demotes the task that ran the change
point, as in the paper).

```sh
RUSTFLAGS="--cfg spawned_sim --cfg tokio_unstable" cargo test --release -p spawned-concurrency \
  --test sim_explore -- --include-ignored --nocapture
```

### Scenario fuzzing (`fuzz/`)

`fuzz/` is a cargo-fuzz (libFuzzer) crate, outside the workspace, whose
target `scenario` decodes each input with `arbitrary` into a `Scenario`: a
simulator seed, a scheduling strategy and up to 64 operations. Everything that
can change a run is in the input, so every execution is deterministic and
replays from the input alone.

| Part | Contents |
|---|---|
| Schedule | `Random` (seeded walk), `Pct { d = 1..4, k = 1..4000 }` (one PCT run) or `Canonical` (smallest ready task), all from `sim::explore` |
| Actors | every start verb (`spawn`, `start`, `start_link`, `start_monitor`) with any placement (default, an async group of up to three systems, `Backend::Async`, `placement_of` the parent), an optional start-time name (three per run), an optional `init_timeout` (10 ms-3.8 s), waited or abandoned (in the call, after a pending poll, or once a failure's notice was diverted; see "Unified start" below); hooks that sleep (virtual time) or panic in `started()`, `stopped()` or the state destructor; `started()` returns ready, `continue_with`, `error`, `ignore` or `stop(reason)`, or panics, and may set the trap flag first |
| Messages | `send` (by `ActorRef` or `Recipient`), requests inline or in their own task with no or any timeout; handler commands: no-op, panic, sleep, stop self with any `ExitReason`, send a `Note`, link, unlink, monitor, trap exits, register a name, stop another actor |
| Signals | link, unlink, monitor, demonitor and `trap_exit` from outside; `stop`, `shutdown`, `stop_with_reason(Kill/Panic)` |
| Timers and time | `send_after`, `send_interval`, cancel; advance virtual time; yield |
| Supervision | trees of up to four children, workers or nested supervisors (two levels), every strategy and restart mode, budgets (`max_restarts` 0-6, window 50 ms-131 s), backoff with or without jitter (fixed seed), startup and shutdown timeouts; per-generation factory errors, factory panics, factory `ChildStart::Ignore` and hook failures (the worker's `started()` outcomes included); `ChildSpec::options` (a start-time name per slot, an `init_timeout`, a label); crash or stop the current generation, stop a nested supervisor, stop or shut down a root |
| Systems | create systems and async groups, `shutdown(deadline)` (generous, short, or after quiescing with an order check), drop a system |

Only `Backend::Async`, async groups and supervisors run: the simulator has
one thread (Thread, Blocking and native placements are outside it, see the
fidelity limits above). A supervisor's initial `start()` is cancelled after
30 s of virtual time, because a subtree that restarts more slowly than its
parent's budget refills legitimately retries forever.

Oracles, checked during and after every run (the failure message is the
oracle's name, so shrinking can match it):

| Contract | Check |
|---|---|
| P1 | No panic escapes the framework into the driver; the simulator reports no deadlock and no livelock (2 million polls) |
| M1, L1, L5 | No handler before `started()` returned or after `stopped()` began; each hook at most once; no `stopped()` after a panic in `started()` |
| D1, D2 | Per-sender FIFO on the driver's lane; no message handled twice |
| R1-R3 | Every request resolves; `Ok` carries its own nonce and the handler ran; `RequestTimeout` never before the timeout |
| X1 | `Down` only for the watcher's own monitor, at most once, with the target's published reason; after quiescing, a live watcher has a `Down` for every exited, non-demonitored target |
| X2 (flush) | No `Down` of a monitor is handled after the driver's `demonitor` of it returned (dispatch and the handler's record are one poll, so a `Down` whose dispatch began earlier is already recorded) |
| X3, X5 | `Exit` carries the peer's published reason; a trapping, still-linked actor gets it (no more often than links were made); a non-trapping one does not survive a peer's abnormal exit |
| X7 | No `Note` from a source after its `Down`/`Exit` at the same receiver |
| X8 | An actor whose only possible stop cause was one driver `stop`, `shutdown` or `stop_with_reason` on it while alive publishes exactly that reason (skipped if a hook panicked; a destructor panic after D is no excuse, L6) |
| X3 (reason) | A standalone, non-trapping actor whose only possible stop cause was its link to a peer survives the peer's `Normal` exit, and after `Shutdown`, `Panic` or `Kill` publishes the peer's reason, so the crash keeps propagating |
| X5 (unlink) | After the driver unlinks two running actors (and does not link them again), neither receives an `Exit` from the other, and a standalone actor whose only stop causes were links to that peer outlives it |
| T1 (cancel) | A timer cancelled at time `c` delivers at most the ticks due by `c` (`send_after`: at most one, none if cancelled before its period; `send_interval`: one per elapsed period) |
| T2 (stop) | A `send_interval` task starts no round after its actor's exit is published: the message is cloned at the top of each round, every clone after the first follows a send in the same poll, and that send found the actor's token (cancelled before publication) not cancelled |
| L7 (monitor waiters) | After the leak checks, in the emptied world: an observer that monitors a live target and exits takes the simulator's task count back to what it was before the observer started (its waiter does not outlive it) |
| L4, M | An actor that panicked exits abnormally; a published reason never changes; an actor nothing could have stopped is still alive |
| V1, V3, V5 | A Temporary child is built at most once per supervisor instance; no factory runs while an earlier generation of its slot (or subtree) is alive; retries per rolling window never exceed `max_restarts` |
| V1, V2 (restart decisions) | In a flat root tree, every replacement follows either the slot's own attempt ending in a way its mode restarts (failed or unpublished attempt, any exit for Permanent, an abnormal one for Transient), or an upstream sibling's attempt ending after the previous attempt began (any sibling for OneForAll, an earlier one for RestForOne). An instance nothing but its supervisor could have stopped needs the second |
| V1, V2, V5 (required restarts) | In a flat root tree the driver never closed and that did not fail, once teardown finds it settled: every published Permanent instance, and every published Transient one that exited abnormally, has a successor, and so does every running, non-Temporary sibling in its cohort (later siblings for RestForOne, all for OneForAll). A missing restart is an exhausted budget that failed to fail the supervisor |
| V5 (exhaustion) | A "restart budget exhausted" failure happens only when, at some moment between the exhausting child's last attempt and the tree's last grant, the grants in the window plus one reservation per sibling reach `max_restarts` |
| V6 | OneForOne: the virtual time from the end of an attempt (its generation's end, owned members included: S8) to the next factory call is the backoff bound for the child's failure streak (from zero through it with jitter, plus 10 ms and a quarter of the bound for clock creep); the streak counts restarts and resets after a generation that stayed ready for `stable_after` (an interval when stability is within 1 ms of the threshold) |
| V4, V9 | `current()` never returns an exited generation; a finished supervisor has every child `Stopped`, `Failed` or `Ignored`, no live generation, and runs no factory afterwards; children stop in reverse declaration order |
| S1-S4 | A complete system shutdown leaves no managed actor running and no coordinator failure; a shut-down system admits nothing; targets stop in reverse admission order (a target's stop is its first `stopped()`, or its state's drop for one that skips `stopped()`, as a non-trapping actor does at system shutdown) |
| M5, S3, S5 | After teardown: every actor state dropped, no registered name left, and the simulator's task count back to its starting value |
| M6 (panic injection) | Every injected-fault payload (message, reply, job result, `done` captures, emit, helper locals, panic payload) is destroyed exactly once: never leaked, never twice |
| L6 (panic injection) | A payload destructor that panics on its owner's own task (a queued message at the death point, a fenced or cancelled job's result, `done` or emit, a reply payload outside the actor's own `reply()` call) is that actor's recorded `cleanup_failure()`; with one stop request as the only cause, the published reason is still the requested one (X8 no longer excuses destructor panics) |
| R1, R6 (panic injection) | Every `Fx` request resolves exactly once, deferred ones included (unbounded deadline; collected at a fence once resolved, at the latest after teardown): `Ok` with its own nonce, `ActorStopped`/`NoProc`, `RequestTimeout` not before its timeout, or `ReplyDropped`/`Overloaded` only for a deferred reply |
| S7 (placement, unified start 4) | A committed start runs (`info().placement`) in its explicit placement, else in its parent's for `start_link`/`start_monitor`, else unmanaged `Async`: a plain start never inherits |
| L8, S7, S9 (commit invisibility, 3) | A stage-1 refusal drops the prepared state in the call, never runs a hook, registers no name, and has its cause: `ParentExited` only for a link or monitor whose parent's exit may have begun, `Closed` only into a shut or dropped system (or an owner's closed scope), `AlreadyStarted` only with a live committed holder of the name; no other stage-1 error |
| L8, L9 (readiness final, 2.3-2.5) | A waiter's `Started` only after `started()` returned ready, checked when the answer arrives; a waiter's `ParentExited` only once its parent's exit began; a failure without `pending` is answered after publication (state dropped, exit published, name free); a start nothing else disturbed answers its plan's row (error, ignore, stop reason, panic, or `InitTimeout` when the timeout is shorter than the hook's sleep; no prediction within 100 ms of it). After teardown, `ready()` of every committed instance (waited, abandoned, `spawn`ed, supervised, or killed before its first hook): the waiter's answer if there was one; the plan's row if no stop cause beyond the commit's reached it or its parent before `started()` returned; `Started` only after a ready return, `InitFailed` only after `error`, `Ignored` only after `ignore`, and an `InitExited` reason equal to the published one. No handler and no `stopped()` after `started()` returned error, ignore or stop |
| L10 (continuation first, 8) | The continuation of `continue_with` is the instance's first turn, before any mailbox entry, and runs once |
| X8 (notice disposition, 5.2, 5.4) | Judged at every fence until teardown, not once: a `start_monitor` waiter that consumed a failure never gets a `Down`; an abandoned one's parent gets exactly one, with the child's published reason (a received one is judged even if the parent dies later; a missing one once the parent answered a fence after the child's publication, however long the child lived after the abandonment); a `start_link` waiter that consumed a failure gets no `Exit` from the child (a late link's `NoProc` aside) when its trap flag at the publication is known (no `trap_exit` between the start and the answer) and the notice could not become one (trapping then, or a dropped or diverted notice; an applied one only with no later `trap_exit`), whatever other `link` of the pair was made; a timed-out, failed, ignored or `Normal` start never stops a waiting standalone parent whose only stop cause is that link, trapping or not; a non-`Normal` `InitExited` stops a non-trapping one: the first fence after the answer must find it exited, with the child's reason when the link is its only stop cause |
| S9 (names, 5.2, 7) | A committed name resolves to its holder from the commit, is never committed while an earlier holder's state is alive, still names its holder in the holder's state destructor, and no longer names it when the parent handles its `Exit` or `Down` |
| S8 (generation end, 4.1) | A `start_link` child of a supervised generation in the parent's system is owned: the slot's next attempt starts only after the previous generation's owned members (transitively) are dropped, and V6 measures from there; an owned child's `Shutdown` or `Killed` from its owner's scope is not a link reason (X3) |
| V1, V2, V7 (`ignore`, 9) | An attempt that ended in `ignore` (factory `ChildStart::Ignore` or an instance whose startup committed `Ignored`): OneForOne never restarts it; in a OneForAll or RestForOne tree that settled without failing, an attempt of an upstream slot after it (a later round covering it) is followed by an attempt of the ignored Permanent child; a tree's start never fails with an `Ignored` cause or on a child whose last attempt was a factory ignore |

Order checks run only after quiescing (timers cancelled, requests collected,
every actor fenced, no child starting or backing off) and when every
`stopped()` fits its shutdown timeout: a missed timeout signals the remaining
siblings early by design. A unit with a linked member is skipped (a later
unit's exit reaches it through the link); a unit whose member's `Down`
handler panicked is excused from stopping in order, but still witnesses
when it finished. Link predictions skip pairs whose trap flag or links
changed inside a handler, pairs that were unlinked, and links made from an
exited actor's context (a no-op).

Running it needs the pinned nightly (`nightly-2026-10-20`, for libFuzzer's
SanitizerCoverage flags) and cargo-fuzz 0.13. cargo-fuzz appends
`RUSTFLAGS`, so every crate in the target, `spawned-rt` and
`spawned-concurrency` included, is instrumented. The crates forbid
`unsafe`, so the runs use `-s none` (no AddressSanitizer):

```sh
rustup toolchain install nightly-2026-10-20 --profile minimal -c llvm-tools-preview
cargo install cargo-fuzz --locked --version 0.13.2
cd fuzz
export RUSTFLAGS="--cfg spawned_sim --cfg tokio_unstable"
cargo +nightly-2026-10-20 fuzz run -s none scenario corpus -- -max_total_time=600
./campaign.sh 3600 2 /tmp/campaign      # fork mode (2 workers), coverage.csv every minute
cargo test --release --test corpus      # seeds and generated inputs, stable Rust, no libFuzzer
```

A failing run prints the oracle, its details, the strategy and seed, and the
path of its decision tape (`SPAWNED_FUZZ_TAPE_DIR`, default
`$TMPDIR/spawned-fuzz`), then aborts so libFuzzer saves the input. To turn
it into a regression:

```sh
cargo +nightly-2026-10-20 fuzz tmin -s none scenario artifacts/scenario/crash-<sha>
cargo run --release --example repro -- artifacts/scenario/minimized-from-<sha>          # decode, run, shrink the tape
cargo run --release --example repro -- artifacts/scenario/minimized-from-<sha> --emit name
cargo test --release --test name
```

`repro --emit` writes `regressions/name.{input,tape}` and `tests/name.rs`:
one test replays the shrunk tape strictly (or, once a fix changed the task
structure so the tape diverges, follows it permissively) and requires the
scenario to pass, and a `#[sim_test(seeds = 32)]` runs the same operations
over other seeds. `--emit` also keeps a passing input (a fixed bug or a
fixed harness false positive) with its own tape; `fuzz/tests/` holds them.
`SPAWNED_FUZZ_TRACE=1` prints each operation with virtual time and poll
count; `SPAWNED_FUZZ_VERBOSE=1` keeps panic output.

The harness builds with the `lifecycle-trace` feature (a default feature
of `fuzz/`), and a few oracles take the causes they cannot predict from the
recorded events (`fuzz/src/evidence.rs`): a supervisor's admission gate
close (`TClose`), a recovery round that stops a slot as collateral
(`CSelect`, `CStop`), and a start's kill and readiness decision (`SKill`,
`SResolve`, ordered in the one unified-start stream).
Recording only appends to buffers inside the step it describes, with no
await or yield, so a run's schedule is the same with the feature on or off:
of 3,053 inputs (the 0.9.0 campaign's artifacts, the regressions and a
corpus sample), the 3,034 that pass both ways have identical polls and
tapes, and the other 19 are the campaign's L8 cases, which
`--no-default-features` (evidence off: no such answer is accepted)
reports at the check. The recorders are
process-wide, so a run holds a lock for its duration: one run at a time per
process (libFuzzer runs one anyway; the corpus tests queue). The simulator
drops a run's remaining tasks after the lock is released, and they may
record more events for the run's ids; the thread's next run (or its exit)
takes those, since one thread's runs never overlap.

TLA+ trace validation of a sample: the harness writes the lifecycle trace
of every finished flat tree (OneForOne
for `Supervision.tla`, OneForAll and RestForOne, cohort actions only, for
`Cohorts.tla`; nested trees are not exported), and
`fuzz/tla-sample.sh CORPUS [MAX] [OUT]` replays a corpus and runs
`trace_check.py` on them (`nix develop -c fuzz/tla-sample.sh ...`).

#### Panic injection

The fault format (`Format::Faults`) adds fault steps: an
operation whose 4-byte discriminant is `7 (mod 8)` is a fault step instead,
and everything else decodes as before, so the committed seeds and the older
regressions (`Format::Base`, `decode`, `assert_passes`, `repro --base`) keep
their meaning. The fuzz target reads the start format (`Format::Start`, see
"Unified start" below), which has the fault steps too. Fault steps arm entry points (`FaultOp::Arm`, each site about
one time in four), send or request `Fx` commands (answer, defer, answer or
drop deferred tokens, start a job, panic, spawn a helper) and arm `Fx`
timers. Payloads are `Bomb`s: armed when their site was armed at creation,
defused by the user code that takes them, so an armed one goes off only where
the framework destroys or copies it on its own. Nothing goes off in the
driver, its request tasks, or inside a handler's own call into the framework
(a refused `pipe` drops `work` and `done` there by design, R7): those are the
caller's context. All of it is harness code: the framework and the default
build are untouched.

Every place spawned runs user code, and how the harness reaches it:

| Entry point | Runs on | Injection | Expected (contract) |
|---|---|---|---|
| `started()` | actor task | `Hooks` bits 0-2 (panic), `started_sleep` | `Panic`, no `stopped()` (L5) |
| handlers (`Do`, `Fx`) | actor task | `Cmd::Panic`, `FaultCmd::Panic` | `Panic`, then `stopped()` (L5) |
| `stopped()` | actor task | `Hooks` bits 3-5, `stopped_sleep`; answers deferred tokens | `Panic` unless killed (L3, L5) |
| `exit_received` | actor task | `EXIT_PANIC` | handler panic (L4) |
| `Down` handler | actor task | `DOWN_PANIC` | handler panic (L4) |
| `Note` handler | actor task | `NOTE_PANIC` | handler panic (L4) |
| state `Drop` | actor task, after D | `Hooks` bits 6-7 | cleanup failure, reason unchanged (L6) |
| queued message `Drop` | actor task, after D | `MSG_DROP` | cleanup failure, reason unchanged (L6) |
| refused message `Drop` | sender (driver, handler or timer task) | `MSG_DROP` | the sender's context |
| timer message `Clone` (`send_interval`) | timer task | `MSG_CLONE` | the timer task ends; the actor is unaffected |
| cancelled timer's message `Drop` | timer task | `MSG_DROP` | the timer task ends |
| reply payload `Drop` (immediate and deferred replies) | wherever the slot dies: caller, deadline service, disposal worker | `REPLY_DROP` | contained off the caller (P1) |
| deferred `ReplyTo`: answered in a turn, a job's `done`, `stopped()`, or dropped | actor task | `FaultCmd::{Defer, Answer, DropToken}`, `Pipe { answer }` | every caller answered once (R6) |
| job work (async, blocking) | job task | `WORK_PANIC` | `JobError::Panicked` (R7) |
| job `done` | actor task (a turn) | `DONE_PANIC` | handler panic |
| job `done` dropped unrun (fenced, cancelled) | actor task or deadline service | `DONE_DROP` | contained; on the owner's task, a cleanup failure |
| job result `Drop` (fenced, cancelled, keyed replacement, deadline, owner exit) | actor task, job task or deadline service | `RESULT_DROP` | contained (R7, L6) |
| job emit `Drop` (`emit`, `emit_at`, fenced or expired) | actor task, job task or deadline service | `EMIT_DROP` | contained |
| panic payload `Drop` | wherever the panic is caught | `PAYLOAD_DROP` (every injected panic) | `dispose_panic` forgets the secondary (L6) |
| `tracing` subscriber | every task that logs | `TRACING` | contained where the contract says so (P1) |
| `Debug` / `Display` of user payloads | none on main | `FMT` | armed for introspection (#301, #304, #305) |
| `ChildSpec` factory (error, panic) | supervisor task | `WorkerDef::{fail_mask, panic_mask}` | a failed attempt (V1-V5) |
| nested `configure` | supervisor task | `CONFIGURE_PANIC` | a failed attempt |
| helper future body, `Drop` | helper task | `Cmd::Helper`, `HELPER_DROP` | `HelperError`, joined by the scope |

Not reachable from the harness (single-threaded simulator, `tasks` mode
only): `threads` mode, `Backend::Blocking`/`Thread` and native groups (their
panic paths are covered by `panic_safety`, `native_mailbox_drop` and
`foreign_panics`), stream listeners (`spawn_listener`, `send_message_on`),
`spawned-test`'s `in_actor` closures, and wakers of user futures.

`cargo run --release --example sites -- CORPUS` replays a corpus and counts,
per site, the runs that armed it and made it go off. On the corpus of a
40-minute run (2026-11-21, fede, 6 workers, 10.6 million executions, no
failure with #309; 5,769 inputs), replayed with the harness of 2026-11-23
(no failure), the runs in which each site went off:
`MSG_DROP` 113, `MSG_CLONE` 36, `REPLY_DROP` 8, `RESULT_DROP` 23,
`DONE_DROP` 47, `DONE_PANIC` 34, `WORK_PANIC` 34, `DOWN_PANIC` 5,
`EXIT_PANIC` 9, `PAYLOAD_DROP` 425, `TRACING` 478, `CONFIGURE_PANIC` 298,
`EMIT_DROP` 50, `NOTE_PANIC` 3, `HELPER_DROP` 6, and `FMT` 0 (the
framework formats no user payload yet). Each site was armed in 400 to 743
runs. (An earlier count also credited a `Clone` panic to the payload's
`MSG_DROP`; subscriber and `configure` panics now carry an exploding
payload too.)

Findings: the payload of a caught panic was dropped in place at the
`started()`, handler and `stopped()` boundaries (both modes), at helpers,
factories and native group roots, so a payload whose destructor panicked
unwound the lifecycle (no `stopped()` after a handler panic, reason "actor
lifecycle unwound"); fixed in #309, regression
`exploding_panic_payload_keeps_stopped` (45 bytes after `tmin`). Harness
false positives kept as regressions: `refused_job_drops_in_handler_call`
(a refused `pipe` drops `work` and `done` in the caller's call, R7) and
`transient_restarts_on_job_payload_cleanup` (a job payload's destructor
failed on the deadline service: still the owner's cleanup failure, which
restarts a Transient child).

CI (`fuzz.yml`) runs rustfmt, clippy and the harness tests (seeds,
regressions, generated inputs) and a 60 s single-process smoke run on pull
requests that touch `rt`, `concurrency`, `macros` or `fuzz`; longer
campaigns are `workflow_dispatch` only. There is no scheduled run.

#### Unified start

The fuzz target decodes its input in the start format (`Format::Start`,
`decode_start`, `assert_passes_start`, the default of `repro`; `--faults`
and `--base` pick the older ones). It is the fault format plus fields
decoded only in it (`scenario::Ext`, which decodes to its default in the
older formats, so their inputs keep their meaning): a spawn's verb,
placement, parent, start-time name, `init_timeout` and whether and when
the wait is abandoned (dropping the `Starting`: in the call, after its
first poll returned pending, or, never polled, once `ready()` answered, so
a failed start's notice was diverted first and is handed on); the
`started()` outcome and trap flag of a worker's hooks; and a supervisor
child's per-generation `ChildStart::Ignore` mask and `ChildSpec::options`
(a start-time name per slot, `fz-start-<run>-<slot>`, an `init_timeout`, a
label). An older input's spawn decodes to what it did before: unmanaged or
managed `spawn`, or a `start_link` abandoned in the call. A start-format
input from before this change (a one-byte abandonment and one more byte
per supervised child) decodes differently.

A waited start's answer is collected by a task of its own (a caller's
context: no injected fault goes off there), checked for readiness as it
arrives and against the plan at the next fence; the notice checks run at
every fence until teardown; `ready()` of every committed instance is read
after teardown. Start-time names are
`fz-start-<run>-<0..2>`, with the run's number in the process, so runs on
parallel threads (the corpus tests) never share one. The oracles are in the
table above (S7, L8-L10, X8, S9, S8, V1 `ignore`). Their predictions skip
what the driver cannot know: a parent's trap flag before its own `started()`
returned (it may set it), a trap flag changed by a `trap_exit` between the
start and the answer (for an applied notice, before the judging fence), a
trap flag or link changed inside a handler, an unlinked start edge, and a
supervised parent's uncounted supervisor stops. For a wait abandoned after
the launch, the parent's trap flag at the publication decides between a
dropped and a handed-on `Normal` notice, so X3 skips that pair while the
parent's own `started()` had not returned at the start.

Each start oracle was checked against a planted bug in `concurrency/`
(reverted after the run): 240 s from the seeds alone, 8 jobs (first crash
in seconds after fuzzing began). Every crash of the three smallest sets
(invisibility, containment, generation end) passes again without the bug.

| Oracle | Planted bug | Fired | First crash |
|---|---|---|---|
| Placement inheritance (S7) | `parent_parts` passes the parent's backend, not its group | S7 (2466 of 2469 crashes) | 1 s |
| Commit invisibility (L8) | a `start_link` refused with `ParentExited` registers its name and leaks the guard | "a refused start's name is registered" | 13 s |
| Readiness final (L8, L9) | `Init::ignore()` commits as ready | L9 handler/`stopped()` after a failure; "Started without started() returning ready" (waiter and `ready()`) | 0 s |
| Notice disposition (X8) | a waiting `start_monitor`'s `Down` is delivered, not diverted | "a Down for a start_monitor whose waiter consumed the failure" | 0 s |
| Timeout containment (X8) | a `TimedOut` link notice is no longer diverted for a non-trapping parent | "a contained start failure stopped its waiting parent" | 10 s |
| Names (S9) | the start-time name is released at D, before destruction | "released before its holder's state was dropped" | 0 s |
| Continuation first (L10) | the continuation is queued behind the mailbox | "a turn ran before the continuation" | 1 s |
| S8 generation end | an owned child holds no lease on its owner's scope | V9 "left a live generation", V3 "replacement constructed while an earlier generation was alive" (the owned child counts under its generation's slot) | 3 s |

The review round of #338 changed these oracles; each change was checked the
same way (180 s, 8 jobs, from the seeds):

| Oracle change | Planted bug | Fired | First crash |
|---|---|---|---|
| X8: an abandoned monitor's `Down` stays owed until the publication | an abandoned, ready `start_monitor`'s `Down` is dropped | "an abandoned start_monitor's parent got no Down" (34 of 34) | 22 s |
| X8: the first fence after an applied `InitExited` is conclusive | a non-`Normal` `InitExited` to a waiting non-trapping parent is dropped | "a non-Normal InitExited spared its waiting non-trapping parent" (37), X3 (10) | 24 s |
| X8: the exit reason when the link is the only cause | an applied `InitExited` reaches the parent as another reason | X3 "published another reason than its peer", from X8's applied check (67 of 67) | 13 s |
| S2/V9: watcher units kept, `stopped()`-less stops seen | system shutdown stops targets in admission order | S2 (13 of 13) | 37 s |
| X8: `trap_exit` tracked through the answer | a trapping waiting parent's notice is delivered, not diverted | "an Exit for a start_link whose waiter consumed the failure" (11 of 11) | 46 s |
| L8: readiness at the answer | the waiter answers `Started` before the commitment | "Started without started() returning ready" (3876 of 3876) | 0 s |
| L8: `ready()` predictions for every ref | `ready()` (not the waiter) reports another reason than the published one | "ready() reported another reason than the published one" (1831 of 1831) | 0 s |
| X8 with abandonment after a diverted notice (generator) | abandoning a wait drops a diverted `Down` | "an abandoned start_monitor's parent got no Down" (92 of 92) | 3 s |
| V7: an ignore never fails a tree's start | a factory `ChildStart::Ignore` fails the attempt | V7 "a tree's start failed on a child's ignore" (358), V1 (7) | 2 s |
| V2: a cohort round restarts an ignored Permanent child | a round retires a parked ignored child instead of starting it | V2 "a cohort round skipped an ignored Permanent child" (1 of 1); also `fuzz/tests/ignored_child_restarted_with_cohort.rs`, which fails under it | 138 s |

#### Release fuzz campaign

Sixty seconds per pull request is a smoke test, not a search: the V1/V2
oracle fixed in #303 was wrong on main and only a long local run found it.
Before each release a multi-hour campaign runs by hand
([release checklist](#release-checklist)), with
`fuzz/release-campaign.sh`:

1. `campaign.sh` in fork mode (default 4 h, 8 workers) from `fuzz/seeds`
   plus the previous campaign's minimized corpus;
2. every crash, timeout and OOM artifact is replayed with `repro` (no
   libFuzzer) and grouped by the failure it reproduces (`OUT/triage.tsv`); a
   wall-clock timeout that does not reproduce under the simulator is reported,
   not emitted;
3. for each distinct failure the smallest inputs are minimized (`cargo fuzz
   tmin`; a minimized input that now fails differently is dropped for its
   original) and the smallest becomes a regression,
   `fuzz/regressions/campaign_<oracle>_<hash>.{input,tape}` and
   `fuzz/tests/campaign_<oracle>_<hash>.rs`: the strict replay of its shrunk
   decision tape (permissive once a fix changes the task structure), plus 32
   other seeds. The test fails until the framework bug or the oracle is
   fixed; it is committed with the fix (and the TLA+ change, if the behaviour
   is modelled), renamed after the cause;
4. the corpus is reduced with `cargo fuzz cmin` (libFuzzer's smallest subset
   with the same coverage, run on a copy) and, if that succeeded and kept
   inputs, replaces the persistent corpus directory
   (`-c`, default `~/spawned-work/fuzz-corpus` on fede), so the next campaign
   starts where this one stopped. It is not committed: `fuzz/seeds` stays the
   small checked-in corpus. A re-triage (`-T`) leaves it alone;
5. `OUT/summary.txt` records the commit, host, time, executions, coverage,
   failures and emitted regressions.

```sh
# on fede, in a spawned checkout under ~/spawned-work, at the release commit
export CARGO_INCREMENTAL=0
nice -n 10 fuzz/release-campaign.sh -t 14400 -j 8 -o ~/spawned-work/fuzz-release-<version>
fuzz/release-campaign.sh -T -o ~/spawned-work/fuzz-release-<version>   # re-triage after a fix
rm -rf fuzz/target                                                      # about 3 GB
```

**First release campaign** (2026-11-21, fede, 2.5 h, 8 workers at `nice
10` on a shared 30-core host, main at `96803e5e` plus the #303 oracle fix):
40.2 million executions (330-1,100 per second), edge coverage 11,380 after
one minute and 12,170 at the end, corpus 6,513 inputs reduced to 4,660
(19 MB). Nine failing inputs, all one failure: the L4 oracle misread the
trap flag of an actor the driver called `trap_exit` on after it had exited, a
harness false positive (regression `untrapped_shutdown_after_late_trap`, the
script's 51-byte minimization; see the table below). No framework bug. With
the oracle fixed, a re-triage (`-T`) of all nine reproduces none.

**0.9.0 release campaign** (2026-12-04, fede, 4 h, 8 workers pinned to
eight cores, at `9d9e97f1`; its library code is identical to the 0.9.0
gate commit `8a9ace9d`): 59.8 million executions (a median of 530 exec/s;
220-820 exec/s in 90% of the one-minute samples), edge coverage
18,561 at the end (feature count 106,366), corpus 10,011 inputs reduced to
7,136 (29 MB). 27 failing inputs, seven distinct failures, all oracle false
positives, mostly in the unified-start oracles of #338 on their first long
run; no framework bug. libFuzzer logged each one as "deadly signal" with no
panic message: `fuzz_one` prints the verdict and calls `abort()` (SIGABRT),
the panic hook is silenced, and fork mode drops the child's output. Replay
an artifact with `repro` (or the fuzz binary with `-runs=1`) to see the
verdict. None reproduces on v0.8.0's target, whose input format differs.
With the oracles fixed (rows "0.9.0 campaign" below, each with the script's
minimized regression), a re-triage (`-T`) of all 27 reproduces none.

The script exits non-zero when any failure reproduces, or when a replay is
unresolved: `repro` hung past `REPRO_TIMEOUT` (900 s) or died without an
oracle verdict (a crash outside the oracles is a failure too). Triage each one as a
framework bug (fix it with the emitted test, and the model in the same PR if
the behaviour is modelled) or a wrong oracle (fix the oracle; the emitted
test stays as its regression). A campaign is clean only when a re-triage
(`-T`) of all its artifacts, on the fixed tree, emits nothing.

**First campaign** (2026-11-11, a shared 30-core Linux server, libFuzzer fork
mode with 4 then 2 workers at `nice 19`, `-s none`): about 3 h 10 min and
20 million executions over eight segments; each segment restarted from the
previous corpus after a harness fix. Throughput was 300-2,400 executions per
second (median about 700) depending on machine load; a single process on
an idle GitHub runner does about 1,100. Edge coverage (libFuzzer `cov`) grew
from 7,900 after one minute to 9,400 after the first hour and 9,965 at the
end (feature count 59,300, corpus 4,700 inputs), still rising slowly.
`fuzz/coverage.sh` on the final corpus: lines covered in
`supervision.rs` 83%, `tasks/actor.rs` 79%, `system.rs` 73%,
`supervision/nested.rs` 75%, `link.rs` 91%, `monitor.rs` 77%, `tasks/time.rs`
100%; threads mode, streams and protocol `Response` are not reachable from
the harness. `fuzz/tla-sample.sh` on the minimized corpus exported 238 lifecycles of
finished flat trees (62 OneForOne, 176 OneForAll/RestForOne) and TLC
accepted all 238.

Every failure was a harness false positive; no framework bug and no
simulator fidelity problem was found. Each is kept in `fuzz/tests/` with the
input and, for random schedules, its tape:

| Oracle | Cause (harness) |
|---|---|
| liveness (fence) | a 1 ms `send_interval` of a 4 s sleep queued hours of work (`interval_sleep_fence`) |
| S2 order | a later unit's abnormal exit stopped an earlier, linked unit through the link before the coordinator reached the units in between (`link_skips_shutdown_order`) |
| V9 order | a `shutdown(0 ms)` that timed out signals every remaining child at once, by design (`short_shutdown_then_ordered`) |
| M5/S3 leak | a dropped system's background shutdown released state after 3.4 s of virtual time, past a 3 s wait (`dropped_system_slow_cleanup`) |
| V9 order | under the canonical schedule a yielding driver starved a child that was already stopping; quiescing now sleeps (`stopping_child_settles_before_order`) |
| X3 | `ctx.link` from an exited actor's context is a no-op (`register_link` sees its own table closed), while linking to an exited peer delivers its reason (X5); found by the generated-input test before the campaign. The asymmetry is not stated in the semantics contract. |
| livelock | a nested subtree that restarts more slowly than its parent's budget refills retries forever; the start is now bounded at 30 s |
| V5 exhaustion | the oracle measured the window at the end of the exhausting child's last attempt, but a collateral OneForAll child reserves only after its round's cleanup, and a superseding round (a sibling's failed rebuild) makes it reserve again later; the oracle now takes the most grants at any moment up to the tree's last grant (`budget_reserved_after_round`) |
| L4 (release campaign) | an actor panicked, then an untrapped `Shutdown` replaced the reason during `stopped()` (allowed for a non-trapping actor), but the oracle took the driver's later `trap_exit(true)` on the exited actor as its flag; a trap flag set on an exiting or exited actor is now unknown (`untrapped_shutdown_after_late_trap`) |
| L4 (0.9.0 campaign) | a handler cleared the trap flag that `started()` had set; a handler panic, then the dropped system's untrapped `Shutdown` replaced the reason before D (allowed: semantics.md L3, `Lifecycle!LateSignalWins`), but the oracle read the stale `InitHooks::trap` record. L4 now uses the last recorded flag (from `started()`, a handler, or a driver `trap_exit`, whichever came last); a driver call that raced the exit records it as unknown (not trapping) until a later known value replaces it. The flag only says how a signal would be handled, so the excuse also needs a cause that could have sent one: a link (to a peer or a `start_link` parent) or its system's shutdown or drop; an administrative stop is not a signal and cannot replace a panic's reason. The same holds for a signal held while `started()` panicked (`handler_trap_then_late_shutdown`) |
| L8 plan (0.9.0 campaign) | an owned (S8) child of a supervised generation was still in `started()` when an ancestor supervisor's shutdown closed the owner's scope gate (row 9, `Shutdown`), or the scope deadline killed it (row 2, `Killed`), as design 4.1 says; supervisor stops are not counted causes, so the plan predicted `Started`. The plan check takes the evidence from the lifecycle trace: `Shutdown` is accepted for a ready plan only if the supervisor whose gate admits the child (the one holding the generation at the top of its owner chain) had recorded its gate close (`TClose`) when the child's `started()` returned (the readiness decision follows in the same poll); `Killed` only if the child's decision recorded row 2 after its kill (`SKill` before `SResolve` in the unified-start stream, so the init timer did not win), which for an owned member the driver did not kill is the scope deadline's. When that gate close was recorded, no row gives `Started`, whatever else could intervene (checked for every waiter answer and every `ready()`); with a ready plan, row 9 is required: `Shutdown`, unless the kill was recorded before the decision (`Killed` with its evidence, row 2 first). A start whose `started()` was skipped because admission had already closed is not excused when a waiter answered it (a possible false positive, not a hidden bug); an abandoned one has no waiter answer and no `started()` cut, so its `ready()` is not compared with the plan (its kind and its reported reason still are) (`owned_start_gate_closed_by_supervisor`, `owned_start_killed_at_scope_deadline`) |
| L8 `ParentExited` (0.9.0 campaign) | the system's shutdown killed a supervised parent waiting on a `start_monitor`, which abandons the wait (design 5.3); the oracle found the parent through `targets()`, which drops a generation once its system shuts down, and saw no exit begun. It now reads the parent's own ref, when the answer arrives: published or exit pending then (a later exit, or the start's own link counted as a stop cause, is no evidence) (`supervised_parent_killed_while_child_starts`) |
| X8 (0.9.0 campaign) | an abandoned `start_monitor`'s `Down` is built after publication and delivered after the cell lock is released (design 5.2 step 6); the parent answered the first fence just before handling it. The `Down` stays owed for up to five fences 10 ms apart, as X1 waits (`abandoned_monitor_down_after_fence`) |
| S2 (0.9.0 campaign) | during ordered shutdown an earlier unit's job finished and its injected `done` panic ended it on its own while the coordinator waited on a later unit. Only the member with an injected panic on its own turn (handler, job callback, `Down`), and a sibling whose stop by a restart round begun at another slot was recorded (`CStop`, only ever recorded while the supervisor's gate is open, so never after its shutdown stopped that generation), are excused from the order; every other member is still checked (`job_panic_during_ordered_shutdown`) |
| V5 (0.9.0 campaign) | a Permanent child died during quiesce's final fences, after the trees had been found settled; the supervisor restarted it after backoff, after V5 judged. The settled stamp is now taken after the final fences, and a slot still running an instance whose exit began is a pending restart. Each attempt decides on one observation of every slot, the last one included: settled with no slot busy and no restart pending, or, at the bound, with no slot busy and every pending restart's instance already published (an unhandled exit, which V5 then reports) (`exit_after_settled_stamp`) |

## Scope

This is generated, model-checked scenario testing on real runtimes, not an
exhaustive scheduler; the coverage-guided fuzzer above runs on the simulator
only. It does not cover bounded mailboxes or supervisor restart policies.
Demonitor flushes a queued `Down` (X2); these campaigns still observe it
through bounded windows and do not claim exhaustive delivery verification.
Do not interpret a passing campaign as proof of race freedom.

## Additional checks

- Concurrent producers verify per-producer FIFO, exactly-once processing during
  normal operation, and reply identity across all four backends.
- Monitor cleanup unit tests verify waiter-owned references are released while
  the target remains alive, after demonitor or owner termination.
- Resource cleanup tests verify timer payloads and pending async streams are
  dropped after shutdown. Blocking iterator `next()` calls are not preemptible;
  the listener checks cancellation before invoking the next call.
- Compile tests (trybuild) accept valid `#[protocol]`/`#[actor]` edge cases and
  snapshot the diagnostics for invalid ones; see
  [Macro diagnostics](#macro-diagnostics).
- Early-stop regressions ensure a cleanup panic remains an abnormal exit.

The Loom tests instrument the actual thread CancellationToken implementation:

```sh
RUSTFLAGS="--cfg spawned_loom" cargo test -p spawned-rt --test cancellation_loom
```

The custom cfg isolates instrumentation from Tokio's own Loom configuration.
These models cover registration/cancellation races, unregistration (a
`CancelRegistration` dropped) racing a cancel, and reentrant callbacks,
not the entire actor runtime. Do not run ordinary actor tests with this cfg.

The reply and job cores of deferred replies share their source with Loom
models that inject Loom's synchronization types (`super::sync`):

```sh
RUSTFLAGS="--cfg spawned_scheduler_loom" cargo test --release -p spawned-concurrency \
  --no-default-features --test reply_slot_loom --test registry_turn_loom --test job_core_loom \
  --test link_fence_loom --test stop_token_loom --test start_commit_loom
```

Two checks keep these models in step with the cores. A direct std or
`parking_lot` atomic, lock or condvar in a core would bypass the shim and be
invisible to Loom: `concurrency/clippy.toml` bans them, and each harness denies
the lint on the `#[path]`-included core, so clippy under the Loom cfg (the
`mailbox-loom` job in `verification.yml`) rejects any that is left; production
shims re-export the same types, so the ordinary build pays nothing and the lint
is allowed there. And `verification/model-map.toml` maps every harness to the
cores it includes (`[loom.*]`): the required `model-sync` check fails a PR that
changes a core without changing one of its harnesses, unless it carries the
`no-model-change` waiver.

`stop_token_loom` shares the private actor stop flag (`src/stop_token/core.rs`).
A stop publishes its flag before notifying Tokio's cancellation waiter; the
message loop checks that flag with one acquire load after receiving and before
dispatch. A rejected receive is retained by the mailbox wrapper until its
callers are answered at the death point. The raw token never escapes
this flat owner and has no child-token API. The flag wrapper adds one allocation
per actor/scope, not per message; the paired churn/heap soak checks its lifetime.
The model checks the check/register/cancel race and visibility of an earlier
reason publication, using a latched notifier stand-in. Tokio's waiter internals
and the raw channel's publish/acquire ordering remain trusted dependencies.
Rust regressions cover cancellation before first poll and foreign-thread
cancellation of a registered waiter. An empty receive polls the latched
cancellation future before parking, including when stop was already requested.
The untraced `stop_receive_probe` regression forces a stop between the historical
pre-check and dequeue; the old loop handled the post-stop request. The probe
also checks retained payload destruction after caller discharge, including
runtime drop with Normal/Shutdown/Panic/Kill requests. CI explicitly enables
only `async`, verifies that both tests are listed, and runs them without
`lifecycle-trace`, whose global trace section would otherwise serialize this
gap. The logical mailbox projects both raw queued items and items retained for
shutdown. Stop/dispatch ordering and the death point remain the existing
`Lifecycle` actions; no timeout or clock contract changes.

`reply_slot_loom` covers the packed slot word (reply, expiry, shortening,
abandon, close, defer at the bound, linked jobs, parked receivers), retaining
a published value when cold metadata is installed and when another publisher
is refused. Removing the terminal pre-check reproduces a lost winning value.
The production slot uses `parking_lot::Mutex` behind a small non-poisoning shim;
Loom substitutes its own mutex in the shared algorithm. This checks the
protocol under the mutex's acquire/release contract, not parking_lot's internal
implementation. A scalar-slot size regression bounds the common allocation;
`registry_turn_loom` the in-turn drop commit against turn end, exit and death,
including zero external tokens, the last token's retirement and two concurrent
drops. Its fast path is checked against an early-retirement mutation that loses
a drop. Ownership holds are distinct from live credits;
`job_core_loom` job admission and rollback at the credit and native bounds,
keyed replacement of a completed job, emits against the terminal notification
and cancel, a delayed emit (`emit_at`) firing against the work's finish (the
terminal held until it fires) and a cancel, native completion against the
owner's cleanup join, and a job's
final destruction after a `Weak` upgrade (modelled `Arc`/`Weak`; the
destruction takes the job set's locks, so running it under one is a Loom
deadlock). Each model was checked against a planted bug.

`link_fence_loom` shares the link table (`src/link/table.rs`: edge
generations, the two-lock install in immutable actor-ID order, receiver-side
fenced delivery, the close at the death point) and the observer's monitor table (`src/monitor/fence.rs`)
with production in the same way; `ActorId`, `ExitReason` and the receiver are
stand-ins, and applying a notice is an append under the receiver's lock. Its
ten tests are explored without a preemption bound; the three-actor death,
unlink and new-link race covers all six actor-ID orderings. Ordering locks by
immutable IDs makes replay independent of allocator address changes, including
parallel libtest runs. Properties: at most one notice per edge generation, none after the receiver's
`unlink` returned or after its own death point, exactly one notice (real
reason or `NoProc`) for a `link` racing the peer's death and none for a
`try_link` after it, a stale generation ignored after unlink and relink, one
edge from concurrent links; at most one `Down`, none after `demonitor` or the
observer's close returned, exactly one (real reason or `NoProc`) for a
`monitor` racing the target's death. Seven planted bugs (no generation check,
unlink keeping the receiver's record, close keeping records, install ignoring
the peer's death, `Down` enqueued outside the lock, registration ignoring the
death point, a close that keeps the table open) each fail at least one test.

`start_commit_loom` checks the unified start's commits and their global lock
order (design `unified-start.md` sections 3, 5.1 and 6) over four shared
cores: `src/system/admission.rs` (the owner gate, then the group, looked
up under the gate, and its lock, then the scope's state: a start's commit
into a group, a supervised generation's `admit_commit`, the readiness commit
and closure), `src/link/table.rs` (`commit_start_edge`: the parent's table,
then its exit request held through the registration),
`src/registry/name_commit.rs` (the name, the innermost lock) and
`src/start/commitment.rs` (`Commitment::decide`: the child's exit request,
then the cell lock with the expiry recheck; the commitment word, the init
timer and its cancellation). Both modes' lifecycles call these
compositions; only the outermost nesting (`reserve_with` running
`edge_commit`, `ready_commit` running `StartupCell::decide`) stays in the
wrappers. The group and scope states, the exit requests and the clock are
stand-ins. Its four tests are explored without a preemption bound:

- `two_commits_one_name`: two starts of one name, by different parents into
  different groups, so only the registry orders them. Exactly one commits;
  the loser reports the holder and applies nothing (no name, no edge, its
  slot returned).
- `ready_commit_races_timer`: the clock, driven apart from the timer's
  delivery, racing the timer's task and the decision, which takes the
  timer's step itself once the instant has passed; and the clock reaching
  the instant between the decision's check and its cell lock. Exactly one
  commitment wins `Pending`, the decision sees `TimedOut` exactly when it
  lost, a ready child is never `TimedOut`, a decision that locks after the
  instant is `TimedOut`, and the timer is cancelled only after the
  commitment's metadata (the cleanup deadline's anchor) is recorded.
- `ready_commit_races_scope_close`: `ready_commit` racing the closure of the
  owner's gate, the group or the scope. A closer that then finds the scope
  not ready never sees it become ready (`ReadyOnlyWhileOpen`).
- `cross_group_commits`: P in G_p starts a linked child in G_c while C in G_c
  starts one in G_p, racing a supervised `admit_commit` into G_c under P's
  gate and a readiness commit in G_p under C's gate. No deadlock (Loom
  reports one when every thread is blocked), and every commit applies.

Every lookup of the group asserts the owner's gate is held.

Planted bugs, each failing its test: the name checked under a read lock and
inserted under a separate write lock (`two_commits_one_name`: two winners);
the timer committing without checking the cell (`ready_commit_races_timer`:
two commitments, a ready child `TimedOut`); the expiry recheck under the cell
lock deleted (`ready_commit_races_timer`: a decision locked after the
instant commits ready); the timer cancelled before the commitment's metadata
is recorded (`ready_commit_races_timer`); admission checked outside the lock
that commits (`ready_commit_races_scope_close`, for each of the three
closers); the group's lock taken before the owner's gate, in the start's
commit or in `admit_commit` (`cross_group_commits`: deadlock); the group
looked up before the gate is taken, in `reserve` or `ready_commit`
(`cross_group_commits`, `ready_commit_races_scope_close`); the parent's exit
request released before the name is registered
(`link_fence_loom::start_edge_commit_races_parent_exit_begin`, which also
registers a name: an exit that began without finding it sees one appear);
the parent's exit request taken before the tables (the same test, whose
competing delivery takes the parent's table, then its request: deadlock).

Run sustained actor creation, traffic, monitoring, and shutdown:

```sh
SPAWNED_STRESS_ROUNDS=100 cargo test -p spawned-concurrency --test actor_scenarios sustained_actor_churn -- --ignored --nocapture
```

This is a correctness/churn campaign with elapsed-time logging, not a comparative
performance benchmark. For process memory measurement, wrap the command with
`/usr/bin/time -v` on Linux or `/usr/bin/time -l` on macOS. No portable RSS threshold
is asserted; allocator retention can differ between platforms.

## Bugs reproduced by these regressions

1. Demonitor and owner shutdown suppressed delivery but retained the monitor
   waiter until target exit, in both execution modes. Waiters are now explicitly
   cancelled and outgoing monitors are drained on every actor exit path.
2. Thread listeners called `next()` even when their actor was already stopped.
   The listener now checks cancellation before polling the iterator.
3. Stopping inside `started()` swallowed a subsequent `stopped()` panic and
   reported Normal. Both execution modes now preserve the panic exit reason.
4. PR #166, links: a `Context::link` made after the target drained its link
   table but before it published completion received no exit signal
   (`linking_in_post_drain_pre_completion_window_delivers_exit`). Link closure now
   stores the terminal reason under the registration mutex.
5. PR #166, links: dropping the owning runtime before a linked actor was first
   polled left its peer running instead of propagating the abnormal exit
   (`never_polled_actor_propagates_runtime_shutdown_to_peer`). Cleanup is now
   built before dispatch. Both #166 regressions are in
   `concurrency/src/link_regression_tests.rs` and failed on the original patch.
6. PR #168, thread mailboxes: the original patch replaced the 100 ms mailbox
   poll with a blocking receive but only woke it from `Context::stop` and `ChildHandle` stop, leaving
   linked exits and framework cancellation unable to wake an idle
   thread actor. One cancellation callback registered at mailbox creation now
   wakes it on every route (`every_stop_route_wakes_an_idle_thread`,
   `cancellation_wakes_the_real_blocking_receive_boundary`).
7. PR #168, thread mailboxes: in the original patch each stop call queued another private Shutdown item,
   so repeated stops during a busy handler grew the control queue without bound.
   At most one is now sent per actor
   (`concurrent_cancellation_enqueues_exactly_one_shutdown`,
   `repeated_stop_during_a_handler_discards_queued_requests`). The #168 tests are
   in `concurrency/src/threads/actor/`.

Reviews and evidence: [PR #166](https://github.com/lambdaclass/spawned/blob/efba24340a01df82f872ec422b9dbaf48f897b04/legacy/docs/reviews/pr-166-links.md) and
[PR #168](https://github.com/lambdaclass/spawned/blob/efba24340a01df82f872ec422b9dbaf48f897b04/legacy/docs/reviews/pr-168-security.md).

Thread actor completion now uses a watch notification, so async exit waits can
be cancelled without leaving a blocking-pool worker waiting for target exit.
A regression with a one-worker blocking pool checks that property.

## Cross-backend, cancellation and panic safety

`mailbox_drop_panic` runs a subprocess matrix of five task placements, 1/2/256
queued panicking destructors and both ordinary/handler-panic shutdown. Its enabled
parent test checks that the child actually ran all 30 cases, observes one Exit
and one Down, verifies pending reply release and preserves the earlier failure.
Both stdout and stderr are drained concurrently, with a 128 KiB stdout control.
Only subprocess helpers are ignored; enabled parent regressions run in normal CI.
Additional cases cover never-polled runtime teardown, cancellation mid-handler,
state-destructor unwind, preserved Shutdown/Kill/linked-panic causes, and native
queued-reply release while ActorRefs remain alive. Native coverage runs without
async features. A never-polled Tracked future test checks cleanup before its lease
is released. The production native send-gate algorithm is also used directly by
`mailbox_admission_loom`; CI explores close/publication races and lost notifications.
`startup_admission` forces a managed root to stay unpolled and contrasts its
no-hook cleanup with legacy ambient startup. The `queued_drop_panic` lifecycle
trace checks transient restart, with a negative control that erases the panic.

Batch 1 of the [database-grade testing program](../ROADMAP.md). All three
suites use handshakes and bounded waits (10 s per wait), never sleeps as
synchronization.

| Suite | Evidence provided | Limit |
|---|---|---|
| `cross_backend` | Request/reply chains, fan-out/fan-in, links with trapped exits, monitors, timers, supervisor restarts (all three strategies) and ordered system shutdown are defined once and run on tasks `Async`/`Blocking`/`Thread`, threads mode, and `async_group`, `thread_group` and (Linux only) `pinned_group`. Outcomes must be identical across placements and match an independent oracle. | Supervisor and system-shutdown workloads run only on execution groups. Six proptest cases per workload by default; not a schedule exploration |
| `cancellation_safety` | Every public async operation (`request`, `request_with_timeout`, `tasks::request`, protocol calls, monitor/link setup requests, `join`/`wait_exit`/`wait_exit_async`, `ready`, `SupervisorBuilder::start` with instant and in-flight factories, `Supervisor::shutdown`/`join`, `SupervisedChild::wait_ready`/`wait_for_generation`, `ActorSystem::shutdown`, `ShutdownReport::wait`, `ScopedTask::join`) is dropped after N polls for N = 0 until it completes or parks. Afterwards the actor stays usable or stops cleanly, effects occur at most once, monitors/links fire exactly once, registrations are released, actor state is freed and shutdown completes | Drop points are poll boundaries reached by the operation's own wakeups; an operation waiting on an external event is dropped once while parked |
| `panic_safety` | A panic in `started`, a send handler, a request handler, `stopped`, trapped `exit_received`, the `Down` handler, a message `Drop`, an abandoned reply's `Drop`, a queued message's `Drop` and `ChildSpec` factories (sync and async). Both modes, every tasks backend and both group kinds, plus OneForOne supervision. Checks the exact exit reason, exactly one `Down` and one `Exit`, registry release, a working bystander and complete shutdown | A queued-drop panic is a single destructor; multi-destructor and per-placement counts live in `mailbox_drop_panic` |
| `foreign_panics` | Panicking global tracing subscribers, process panic hooks and abandoned reply destructors. Bounded subprocesses isolate global state and abort-sensitive cases. Strict enabled tests preserve lifecycle panic reasons and stopped hooks and require supervised replacement to succeed | A panicking process panic hook aborts in plain Rust too; the test documents that limit |
| Job and link trace-lock regressions | Refused notification/emit captures (cancelled and completed jobs), and linked-delivery panic payloads/subscribers (death and late `NoProc` notices), must allow another thread to enter the trace section. Link diagnostics also probe the receiver table. These tests failed before the fixes and run explicitly in `tla-traces` CI | Checks destructor/diagnostic placement around the existing protocol; model transitions and fences are unchanged |
| Deadline worker startup | `reply::deadline::thread_service::failed_service_start_reclaims_storage_and_allows_retry` injects creation errors and panics, checks the failed Service allocation is reclaimed, then retries through the same OnceLock | If the OS cannot create the worker, startup panics rather than accepting an unserviceable deadline; normal actor panic handling applies. No failed allocation is leaked |
| Job payload containment | `refused_job_payload_panics_are_contained` reproduces escaped drops in both modes; `held_job_result_panics_do_not_interrupt_cancellation` covers cancel, deadline, replacement and owner discharge, including deferred disposal until callers are answered | A held terminal already wraps its result in `Contained`; refused immediate results/emits need the same protection |
| Deadline clock ownership | Simulator-build unit regressions retain the owner's world when another is entered, report foreign-thread scheduling as a determinism leak, and expire a native owner's deadline without any runtime. Setup before `block_on`, runtime-drop cycle breaking and fresh reply-pair owners across seeds are covered too. All run explicitly in sim CI | Native threads themselves are not deterministic; a deadline is serviced in its owner's clock domain |

```sh
cargo test --locked -p spawned-concurrency --test cross_backend --test cancellation_safety --test panic_safety --test foreign_panics
cargo test --locked -p spawned-concurrency --no-default-features --features threads --test panic_safety
PROPTEST_CASES=256 cargo test --locked -p spawned-concurrency --test cross_backend
SPAWNED_CANCEL_REPORT=1 cargo test --locked -p spawned-concurrency --test cancellation_safety -- --nocapture
```

Proptest prints the shrunk failing workload parameters and persists the seed
under `concurrency/tests/*.proptest-regressions`; replay with
`PROPTEST_RNG_SEED`. The `robustness` workflow runs these suites with more
cases and repeated runs.

**Compared across placements:** reply values, per-sender message order, exit
reasons including panic text, Down/Exit counts and reasons, timer delivery sets,
restart generations and factory calls, supervisor and system shutdown order.
**Allowed to differ:** timing, thread identity, `ActorId`/`MonitorRef` values
(mapped to logical indices), cross-sender interleaving at one actor, and
arrival order between distinct timer deadlines. One lifecycle difference is
the intended contract, asserted by
`stop_before_first_poll_follows_managed_and_legacy_contract`: since 0.9 every
placement runs both hooks when stopped (`ChildHandle::stop`) before startup
(the stop waits for `started()`, OTP); a managed actor whose admission closes
before startup skips both and drops its state (`startup_admission`).

**Cancellation contract observed:** `request`-family futures are `async fn`
and enqueue nothing until first polled; after that, dropping the caller never
cancels the effect. Protocol methods send when called, so dropping the returned
`Response` (even unpolled) never prevents the effect. `Supervisor::shutdown`
and `ActorSystem::shutdown` request stop on their first poll; an unpolled future
requests nothing. A dropped `SupervisorBuilder::start` closes the tree and
cancels in-flight factories.

**Queued-message destructor panics:** a queued message whose `Drop` panics
while a stopping actor discards its mailbox publishes the trappable
`Panic("queued message destructor: <panic payload>")` in both modes, on every tasks placement
and under supervision; a trapping linked observer receives one `Exit` and one
`Down` and survives. The receiver-owned boundary also runs when an actor future is canceled or never
polled. A previously committed Shutdown/Kill/linked-panic cause takes precedence;
`ChildHandle::mailbox_cleanup_failure()` retains the secondary queued failure.
The enabled subprocess matrix covers multiple panicking destructors and actor
state destruction without depending on the last ActorRef being dropped.

## Toolchain

The repository's `.tool-versions` selects Rust 1.93.0. The workspace tests,
including generated cases and compile diagnostics, have been validated with
that compiler. Proptest and trybuild are dev-dependencies; proptest's unused
default features are disabled. Cargo generates the lockfile.

### Macro diagnostics

`concurrency/tests/protocol_compile.rs` runs trybuild over
`concurrency/tests/ui-pass/*.rs` (must compile and run) and
`concurrency/tests/ui/*.rs` (must fail with the exact `.stderr` snapshot).
Fail cases are named `protocol_*` or `actor_*` after the macro under test and
cover receivers, generic and borrowed parameters, return types, timeout
attributes and options, duplicate and colliding methods, non-trait/non-impl
items, handler and lifecycle-hook signatures, async/sync mismatches, missing
protocol handlers and attribute parameters.

The `#[actor]` lints (ROADMAP rank 6b) are warnings, so their cases set
`#![deny(warnings)]`: `ui/actor_lint_shared_state.rs` must fail with one error
per shared-state pattern, and `ui-pass/actor_lint_allow_shared_state.rs` and
`ui-pass/actor_lint_ordinary_fields.rs` must compile with none (opt-out,
ordinary fields, `Arc` of immutable data). Test builds always unwind, so the
`panic = "abort"` warning is checked by the `panic-abort` CI job instead: it
builds the two-actor `chat_room` example under the `panic-abort` profile and
expects exactly one warning.

Snapshots depend on the exact compiler, so the test compares `rustc --version`
with the version in `.tool-versions` (the one every CI job pins) and, on any
other compiler, prints a notice and passes without running the cases.

```sh
cargo test --locked -p spawned-concurrency --test protocol_compile              # pinned toolchain
SPAWNED_UI_TESTS=1 cargo test -p spawned-concurrency --test protocol_compile    # force on another toolchain
TRYBUILD=overwrite cargo test -p spawned-concurrency --test protocol_compile    # regenerate snapshots (pinned toolchain only)
```

When bumping the pinned toolchain, update `.tool-versions` and the CI
`dtolnay/rust-toolchain@` pins together and regenerate the snapshots in the
same change.

## Debug future layouts

`future_layout.rs` pins the shapes that application futures inherit. Run it
with default features and `--features metrics`.

- `tasks::ActorRef` and `Context` must be exactly one pointer (also inside
  `Option`): both share one `Arc`'d state. Owned handles are moved through
  application futures, and debug builds give every move its own stack slot, so
  each handle word is repeated across callers' frames. The 10-11 word handles of
  0.7.1 (0.5.0: 4 words) cost Ethrex's debug `rpc::` tests ~136 KiB of thread
  stack through an RPC context holding three handles; one-pointer handles took
  its minimum from 2052 KiB to about 1850 KiB (0.5.0: 1919 KiB).
- Send, protocol-call and an RPC-shaped nested dispatch future are compared
  with the same shapes over a one-word stand-in handle, which catches handle
  growth.
- On Linux x86_64 (Rust 1.93) absolute budgets also cover `Response<T>`, the
  protocol call and RPC dispatch futures, and owned/configured request futures,
  so growth of `Response<T>` or the request path fails even when the handles
  stay one pointer.

Matching layout is a regression check, not proof that Ethrex's RPC tests pass
at a 2 MiB debug stack; rerun them (`RUST_MIN_STACK` bisection of
`cargo test -p ethrex-test --test ethrex_tests rpc::`) when handles or request
futures change. Earlier probes comparing fc35abaf, 35bea650 and the compact
sender are in the [round-2 evidence](https://github.com/lambdaclass/spawned/blob/efba24340a01df82f872ec422b9dbaf48f897b04/legacy/verification/evidence/v071-review-round2/README.md).

## Stack-depth budgets

`stack_budget.rs` complements `future_layout.rs`: instead of `size_of`, it
bounds the stack a real workload uses. A nested request chain mirrors a client
RPC path (A awaits a protocol request to B, B to C, C to D; 1 KiB inline
payload plus a 64 KiB body; `SPAWNED_STACK_DEPTH` changes the depth) on an
`async_group`, a `thread_group`, the ambient runtime and in threads mode, plus
supervisor start, restart and shutdown and `ActorSystem::shutdown`. Each
scenario runs in a child process with `RUST_MIN_STACK` set to its budget, so
framework, tokio and libtest threads all get that stack, and the client is
driven from a `std::thread` with the same `stack_size`. An overflow aborts the
child and fails the parent.

Budgets are about 1.5x the measured debug minimum. aarch64-apple-darwin: 104
KiB for the request chains (minimum 68), 80 KiB for supervision (52) and 32
KiB for threads mode (20); release minimums are 8 to 20 KiB. x86_64 Linux
(Rust 1.93, v0.7.1): 132 KiB for the chains (80 to 84), 120 KiB for
supervision (80) and 68 KiB for threads mode (40); release chains need 28 KiB.
The async chain does not grow with depth, since each hop is its own task; the
deepest single poll on a group worker sets the minimum. Linux aarch64 cannot go
below glibc's 128 KiB thread minimum, so there the test only guards against
gross regressions. The table with all numbers is at the top of
`stack_budget.rs`. Re-measure with:

```sh
cargo test -p spawned-concurrency --test stack_budget -- --ignored probe --nocapture
cargo test --release -p spawned-concurrency --test stack_budget -- --ignored probe --nocapture
```

## Execution guarantees

The full list of guarantees, each mapped to the invariant, test or example in
this document that checks it (and the ones not yet checked), is the
[semantics contract](design/semantics.md).

Protocols continue to separate application logic from message dispatch. Each
actor handles one message at a time, with both async and synchronous thread
execution supported. No restart or queue-capacity policies are added by these
tests. See CHANGELOG.md for the observable lifecycle corrections.


<a id="managed-execution-and-recovery-main-unreleased"></a>

## Managed execution and recovery (v0.7)

`execution_groups` exercises foreign-thread helper routing, placement closure,
readiness, shutdown report retention, scoped registrations, helper panic/abort,
and native helper completion. `supervision` exercises fresh identities/state,
restart modes, shared retry budgets, construction failures/panics, startup
cancellation/rollback, reverse dependency shutdown, backoff cancellation and
stuck helper/`stopped()` cleanup with no overlapping replacement. Policy tests
exercise retry-window boundaries and reproducible capped backoff/jitter.
These are controlled failure tests, not a deterministic executor or a claim that
all OS schedules were explored. CI also runs both asserted capability examples.

The [implementation review](https://github.com/lambdaclass/spawned/blob/efba24340a01df82f872ec422b9dbaf48f897b04/legacy/docs/reviews/execution-groups-supervision-implementation.md)
archives 33 focused integration tests, full workspace/default/all-feature gates,
strict Clippy, eight examples and 20 fresh-process repetitions of the 32-iteration
crash/producer/shutdown race (640 iterations). These explore ordinary OS/Tokio
scheduling; they are not deterministic delivery simulation.

## Formal model, trace validation and mutation testing

`verification/tla/Supervision.tla` models the implemented OneForOne supervisor
(`run_supervisor`/`run_child`): restart modes, the shared rolling budget,
ordered startup, reverse shutdown, shutdown deadlines and stuck cleanup. TLC
checks seven safety invariants (including at most one live generation per child,
no publication of a stale generation, and no ready report for a partly started
tree), action properties (no start after close, restarts follow the design's
mode table, reverse-order shutdown) and liveness (a closed supervisor finishes).
Five bugs injected into the model are each caught, so the properties are not
vacuous. See [the model README](../verification/tla/README.md).

With the `lifecycle-trace` feature (off by default; compiled out otherwise) the
supervisor records one event per model action. `supervision_trace` drives real
actors through restart, failure, backoff, timeout and deadline scenarios plus
seeded random runs, and TLC checks every recorded trace is a behavior of the
model. Hand-edited traces are rejected at the edited event. Trace validation
found one model gap (a running child may exit with `Shutdown` while the
supervisor is open, via `ChildHandle::shutdown`); no implementation deviation.
`lifecycle_trace` does the same for the base actor lifecycle against
`Lifecycle.tla` (exit signals, stops, links, monitors, requests, `stopped()`
run or skip, the death point, runtime drop and publication, in both modes;
eleven edited traces must be rejected). `coordinator_trace` does it for the
`ActorSystem` shutdown coordinator against `Coordinator.tla` (ordered stop,
grace expiry and kill, panic fallback, runtime release; seven edited traces
must be rejected).

Apalache checks that the safety invariants of `Supervision`, `Cohorts`,
`NestedSupervision` and `Coordinator` are inductive (`Init => IndInv`,
`IndInv /\ Next => IndInv'`), so they hold at any depth, for the configured
sizes (5 children and `max_restarts` 4, also 10/10, for `Supervision`; 8 and
32 shutdown targets for `Coordinator`); guard-removal negative
controls must break induction. See [the model README](../verification/tla/README.md#inductive-invariants-apalache).

```bash
nix run .#check-tla                                   # model check (TLC via the flake)
nix run .#check-apalache -- --negative-controls       # inductive invariants (Apalache)
cargo test -p spawned-concurrency --features lifecycle-trace,failpoints --test supervision_trace --test lifecycle_trace --test coordinator_trace
nix run .#check-tla -- --traces target/lifecycle-traces
```

### Trace coverage

`verification/tla/trace_coverage.py` measures which model actions, projected
states and transitions the recorded traces reach, so unreached model behavior
becomes a list of missing tests. Keys are defined in TLA+ and computed by TLC
on both sides: over every reachable state of the CI configurations, and along
each accepted trace. With `LIFECYCLE_TRACE_ALL=DIR` every finished supervisor
in any test binary built with `lifecycle-trace` writes its traces there, so the
whole suite (integration, proptest policies, cross-backend, failpoints)
contributes, not only the dedicated trace tests. `coverage_trace` adds six
tests for the top-ranked gaps (an attempt abandoned when startup is dropped,
startup cancelled during backoff, shutdown while a restart is under
construction, a Transient replacement exiting in `started()`, a crash while a
sibling is starting, a nested leaf restart). Every PR prints the report and
fails only if an action covered in `coverage-baseline.json` is lost. Numbers,
method and the remaining gaps: [trace coverage](../verification/tla/README.md#trace-coverage).

```bash
cargo test -p spawned-concurrency --features lifecycle-trace,failpoints --test supervision_trace --test cohort_trace --test tree_trace --test nested_supervision --test coverage_trace
nix develop -c python3 verification/tla/trace_coverage.py --traces dedicated=target/lifecycle-traces --model-keys verification/tla/coverage-model.json.gz
```

All crates are `#![forbid(unsafe_code)]`, so Miri is not run; ThreadSanitizer
runs the lifecycle tests in CI. `cargo mutants` over `supervision.rs` and
`system.rs` runs weekly. The remaining surviving mutants are race-only guards
(`can_start`, `register`, `lease` checks only reachable in narrow windows),
redundant system-level safety nets (group teardown also stops supervised
children) and simple accessors. The backoff and jitter seed mixing mutants are
killed by the Kani proofs below, and by unit tests so that `cargo mutants`
(which does not run Kani) sees them caught too.

Most other survivors are equivalent in a default build: arguments of
`lifecycle-trace` events (`count`, trace indices), code behind `metrics`
or `diagnostics`, the random seed fallback, and the
`with_pair` lock order flipped to `>`/`<=` (any consistent order is
deadlock-free; `==`, which is not, is caught). Run cargo-mutants with the
feature that compiles a mutated line before treating it as a gap. Code inside
`macro_rules!` bodies is not mutated at all, so keep lifecycle code out of
single-use macros.

### Model sync

Models track the code: a PR that changes behaviour a TLA+ model specifies
updates the model in the same PR, and drift is a bug. The `model-sync` job
(`.github/workflows/model-sync.yml`) checks four things mechanically.

- **Paths.** `verification/model-map.toml` maps code to the models that
  cover it (for example `actor_cleanup.rs`, `link.rs`, `monitor.rs` and the
  actor loops to `Lifecycle`; `supervision.rs` and `supervision/` to `Supervision`, `Cohorts`
  and `NestedSupervision`; `system.rs` to `Coordinator`). If a PR changes a
  mapped file but none of its models (the model, its MC configurations,
  inductive or coverage modules, or trace spec; a comment-only model edit
  does not count, and one covering model is enough), the job fails. Changes to
  comments only, or only inside a `#[cfg(test)] mod` block, are exempt (the
  file's code outside test modules must be unchanged, so removing
  `#[cfg(test)]` is not exempt); when the script cannot tell, it requires
  the waiver. The waiver is the
  `no-model-change` label AND a PR body line `Model: no change because
  <reason>`. In the merge queue the step passes, which is sound because
  `model-sync` is a required check on the PR.
- **Trace events.** Every action name the code can record with the
  `lifecycle-trace` feature (the string literal, or the literals of an
  `if .. else` chain, passed to each emitter listed in the map, such as
  `Event::new`, `Event::sup` and `TreeEvent::new`) must be an `e.a = "..."` arm of its trace spec, or be
  declared in the map as translated by `trace_check.py` or rejected on
  purpose (`Unmodelled`). A non-literal action name, an event struct with no
  map entry, or a cohort event filter that differs from `TraceCohorts.tla`
  fails. Warnings list spec arms no code emits and model actions no trace
  spec takes (except those declared unlogged, such as `WindowExpire`). The
  event names are strings, not an enum, so this is a source scan rather than
  a compile-time `match`; the mapping it checks lives in TLA+.
- **Models with trace validation.** Every model in `verification/tla` needs
  a map entry and trace validation, checked statically: a `Trace*.tla` that
  extends the model, is named in `trace_check.py`, and has arms that events
  the code emits reach (the `tla-traces` job replays the recorded traces). A
  model checked by TLC alone can drift from the code unnoticed, so it fails
  unless it has a `tlc_only` allowlist entry with a reason and a tracking
  item. `check-model-sync.py models` prints the current list.
- **Coverage floors.** Each trace-validated model has a `coverage_floor`: the
  action keys the dedicated trace tests cover in
  `verification/tla/coverage-baseline.json` (Supervision 42 of 46, Cohorts
  48 of 54, Nested 11 of 11, Coordinator 9 of 9). The `tla` job already fails when a baseline key
  stops being covered; this check fails when the baseline shrinks below the
  floor, so coverage only grows. Raise the floor when coverage grows.

```bash
python3 scripts/check-model-sync.py events
python3 scripts/check-model-sync.py models                      # inventory: trace validation and coverage floors
python3 scripts/check-model-sync.py paths                       # this branch against origin/main
python3 scripts/check-model-sync.py paths --pr 123              # with that PR's labels and body
python3 -m unittest scripts/tests/test_model_sync.py            # self-tests and negative controls
```

## Planted-bug sensitivity

Mutation testing breaks one operator at a time. To measure whether the stack
catches the bugs a reviewer would actually miss, 24 realistic bugs were written
(plus 10 for the 0.9 unified start, patches 25-34: the init timer, the
notice disposition table, the answer after publication, the held administrative stop,
held signals, the stage-1 parent check, the decision precedence and row 9)
by hand (`verification/planted/patches/`, one patch each, listed in
`INDEX.tsv`) and each was run, alone, against six layers. Later bugs are
added with the fix they guard, numbered by PR (25-34 #293, 35 #310, 36 #311,
37-39 #308, 40 #315, 41-42 #321, 43-55 for the unified start's 16.5 rows,
"Unified start patches" below), and run on the layers that target them
(their rows say which):

| Layer | What runs | Budget |
|---|---|---|
| T | `cargo test -p spawned-concurrency --features failpoints` (unit, integration, proptest at 32 cases, failpoints; real Tokio) | 900 s timeout |
| S | Simulated suites (`scripts/run-sim-tests.py`, 8 seeds per `sim_test`, 200 for the `sim.rs` sweeps) | 120 s per test |
| C | Fuzz harness tests on stable (`cd fuzz && cargo test --release`: 64 seeds, 64 generated inputs, the regression inputs) | none |
| F | `cargo fuzz run` from `fuzz/seeds`, one process | 600 s |
| V | TLA+ trace validation of the lifecycles recorded by the dedicated trace tests (`Supervision`, `Cohorts`, `NestedSupervision`) | none |
| K | Kani proofs of the supervisor arithmetic (`cargo kani`, every non-slow harness in `concurrency/src/kani_proofs.rs`; `KANI_ENV` names a file to source for a private install) | 3600 s |

```sh
verification/planted/run.sh -l TSCFVK -f 900 -o /tmp/planted baseline   # control: every layer must miss
verification/planted/run.sh -l TSCFVK -f 600 -o /tmp/planted             # every patch
verification/planted/run.sh -l TS -o /tmp/planted verification/planted/patches/09-*.patch
```

The runner applies a patch, runs each layer, records `caught`/`missed` and the
wall time in `OUT/results.tsv`, then reverts the patch and deletes any proptest
seed files the run created (a seed found under one bug must not help the next).
Simulator and fuzzer tapes go to `OUT/tmp`. Patches touch
`concurrency/src` only. CI never runs them, but the required `model-sync`
check runs `git apply --check` on every patch, so a PR that moves planted
code must regenerate the affected patches (same fault, new location).

Regenerated after 0.8.0 (the 0.8 lifecycle rewrite and the file splits had
left 11 patches unapplicable), each planting the same fault where the code now
lives: 04 (`supervision.rs`), 10, 12, 13 (`link.rs`), 11 (`link/table.rs`),
14 (`child_handle.rs`), 15, 16 (`monitor/fence.rs`, shared by both modes),
17 (`monitor.rs`), 19 (`tasks/actor/lifecycle.rs`), 20
(`tasks/actor/actor_ref.rs`). Three are adapted to the 0.8 design: 11 keeps
the *caller's* record (the receiver-side fence makes dropping only the peer's
record harmless); 12 delivers `Normal` instead of `NoProc` (0.8 linking to a
dead peer reports `NoProc`, OTP's `noproc`); 14 plants the fault in
`ChildHandle::stop_with_reason(Shutdown)` (`shutdown()` was removed in 0.8;
since 0.9 it rewrites any `Shutdown(_)`, payload included, and
`shutdown_payload::*::exit_signal_with_payload_ends_or_is_trapped` catches it).
A spot check with each applied (unit and integration tests only) caught 04,
10, 11, 12, 13, 15, 16 and 19; 15, a miss in every layer below, is now caught
by `demonitor_before_target_dies_suppresses_down` and
`demonitor_releases_waiter` in both modes. The table predates the
regeneration except rows 15 and 17 (rerun below); rerun the matrix before
citing rows 04, 10-14, 16, 19 and 20.

Regenerated in #337, when the start's commit and readiness moved into the
Loom-shared cores, each planting the same fault where the code now lives:
25 (`start/commitment.rs` `Commitment::time_out`), 32 (the parent-exited
check passed to `link::commit_start_edge` in `tasks/actor/lifecycle.rs`), 34
(`system/admission.rs` `ready_commit`). Each still fails its regression
check: 25 `start::parent_exit_tests::a_timer_firing_after_a_ready_commit_loses`
(and Loom `ready_commit_races_timer`), 32
`start_races::start_link_through_an_exiting_parent_is_refused` and 34
`start_races::ready_after_the_group_closed_fails_the_start` (both on Tokio
and under the simulator; 34 also Loom `ready_commit_races_scope_close`).

**Results** (2026-11-12, after the follow-ups below, `53c0995d`, the 30-core
shared server at `nice 19`, one patch at a time). Times are seconds for the
whole layer (T, S, C, V, K) or to the first failing input (F, from the seed
corpus; "<1" means a seed or one of the first inputs), with the fuzzer oracle
that fired. A dash is a miss. The unpatched control missed in every layer,
including 900 s (440,000 executions) of fuzzing; a second 900 s control (770,000 executions) after
the last oracle change (X3 for `Normal` peers) also missed. Row 10's C and F
cells are from that rerun; the first matrix (without that oracle) missed both.
Rows 15, 17 and 22 are from a rerun on 2026-11-17 with the regenerated
patches and the X2, L7 and T2 oracles (layers T, S, C and F, F for 300 s, the
same server under heavy load at `nice 10`, so T and S times are about three
times the other rows'); its unpatched control missed in C and in F (300 s,
240,669 executions).

| # | Bug | T | S | C | F | V | K |
|---|---|---|---|---|---|---|---|
| 01 | Restart window admits `max + 1` restarts | 47 (1 unit test) | - | - | - | - | 109 |
| 02 | A restart exactly `window` old still counts | 52 (same unit test) | - | - | - | - | 114 |
| 03 | RestForOne rebuilds the failed child and the ones *before* it | 67 | 20 | - | 10 (V1/V2) | 17 | - |
| 04 | Transient restarts after `Shutdown` | 56 | 17 | - | 6 (V1/V2) | 16 | - |
| 05 | Temporary sibling rebuilt as OneForAll/RestForOne collateral | 46 | 17 | - | 2 (V1) | - | - |
| 06 | Backoff failure streak never resets after a stable generation | 48 (1 test) | 16 | - | 36 (V6) | - | - |
| 07 | Supervisor stops children in declaration order | 44 | 19 | - | 3 (V9) | 15 | - |
| 08 | Exhausted budget retires the child instead of failing the supervisor | 212 (19 tests) | 14 | 8 | 2 (V5) | 14 | - |
| 09 | Nested supervisor's restart mode ignored (always Permanent) | 44 (1 test) | 14 | 8 | <1 (V1) | - | - |
| 10 | `Normal` exit kills a non-trapping linked peer | 46 | 15 | 8 | 1 (X3) | - | - |
| 11 | `unlink` is one-sided (the peer's death still signals the caller) | 43 (2 unit tests) | - | - | 17 (X5) | - | - |
| 12 | Linking to a dead peer reports `Normal`, not `NoProc` | 54 | - | 8 | <1 (X3) | - | - |
| 13 | Actor killed through a link exits `Normal` (no transitive propagation) | 43 | 17 | 9 | <1 (X3) | - | - |
| 14 | An administrative `Shutdown` stop commits `Normal` | 44 | 17 | 9 | <1 (X8) | - | - |
| 15 | Monitor waiter delivers `Down` after `demonitor` removed it | 187 (7 tests) | 77 (1 test) | 31 | 45 (X2) | - | - |
| 16 | Monitoring an already-dead actor gives no `Down` | 137 | - | 9 | 5 (X1) | - | - |
| 17 | Exiting observer does not cancel its monitor waiters | 155 (4 tests) | 60 (1 test) | 37 | <1 (L7) | - | - |
| 18 | Managed actor's registered name never removed | 64 | 12 | 11 | <1 (S5) | - | - |
| 19 | Run loop keeps handling queued messages after stop (D4) | 47 | 13 | - | 244 (X3) | - | - |
| 20 | `ActorRef::send` enqueues from a spawned task (breaks D1) | hang (1 unit test) | 13 | 8 | <1 (D1) | - | - |
| 21 | `send_after` ignores its own cancellation token | 41 (1 unit test) | - | 8 | <1 (T1) | - | - |
| 22 | `send_interval` keeps ticking after its actor stops | 149 (2 tests) | 66 (1 test) | 30 | 52 (T2) | - | - |
| 23 | System shutdown stops targets in admission order | 65 | 12 | 8 | <1 (S2) | - | - |
| 24 | System shutdown ignores admission order between actors and trees | 40 | 13 | - | 11 (S2) | - | - |
| 35 | A round's collateral stop is never killed; stuck after one interval (V3) | 116 (2 tests) | 55 (1 test) | n/r | n/r | 50 (1 trace rejected) | n/r |
| 36 | Shutdown loop gives up on a stopped child at one interval, racing its kill (V3) | 104 (1 test) | 52 (1 test) | n/r | n/r | 25 | n/r |
| 40 | A generation stopped before publication is never killed; stuck after one interval (V3) | <1 (2 tests) | 4 (2 tests) | n/r | n/r | 3 (1 trace rejected) | n/r |
| | **Caught** | **24** | **18** | **14** | **22** | **4** | **2** |

Rows 35, 36 and 40 ran layers T, S and V only, so they are not in the totals
(n/r: not run). Row 35: T and S on 2026-11-21 at `c08d3202`; V on
2026-11-23 on a laptop, the collateral trace test and its check only. V
catches it because the trace scenario runs its stuck case first and writes
each trace before checking the exit reason, so the bug's `CStuck` without
a `CKill` reaches the model. Before, the scenario failed waiting for the
kill and wrote no trace. Row 36: 2026-11-21 at `4efd08ab`.
Row 40 (2026-11-23, on a laptop) ran only the targeted tests in each layer:
`collateral_kill`'s two unpublished tests for T and S, and the unpublished
trace scenario and its check for V; it is not in the totals either.

**Unified start patches** (25-34, 43-55; 2026-12-04, on a laptop, through
`run.sh`). The T, S and V layers ran on 25-34 on this branch before its
rebase onto #337, and on 43 the T and S layers only. After the rebase onto
#337, T ran again on 44-50, 52, 54 and 55. Every patch was also checked
by its targeted tests: `start_sim` on the simulator, `start_races`,
`start_trace` (with its trace check for 45), the unit test, and
`start_commit_loom` for 25, 51 and 55. After the review of #344 the
targeted runs were repeated against the revised tests.
The runner logged no times (`bc` is not in the dev shell). The unpatched
control missed in T, S and V (97 traces accepted).

| # | T (failing tests) | S (failing sim tests) | V | Loom |
|---|---|---|---|---|
| 25 | unit `a_timer_firing_after_a_ready_commit_loses` | runner: - (before `late_timer_task_after_a_ready_commit`); targeted: `start_sim::late_timer_task_after_a_ready_commit` (PCT d=1, d=2, DFS) | - | `ready_commit_races_timer` |
| 26 | `start_sim::{abandon_races_publication, child_dies_in_started_racing_commit, failure_races_ack}`, `start_contract::*::failed_start_notices_follow_the_disposition_table` | the same | 6 of 97 rejected | n/r |
| 27 | `start_sim::{child_dies_in_started_racing_commit, failure_races_ack}`, `start_contract::*::failed_start_notices_follow_the_disposition_table` | the same | 2 of 97 rejected | n/r |
| 28 | `start_races::a_failed_start_answers_after_the_state_drop`, `start_contract::*::init_outcomes_answer_after_publication_without_stopped`, 4 more | `start_contract::threads_mode::init_outcomes_answer_after_publication_without_stopped` (native threads) | 9 of 96 rejected | n/r |
| 29 | 10 tests (`startup_admission`, `semantics_gaps`, `cancellation_safety`, ...) | 5 (`exit_signals_sim`, `startup_admission`, ...) | - | n/r |
| 30 | `start_sim::held_signals_resolve_by_precedence`, 8 more | `start_sim::held_signals_resolve_by_precedence`, `sim_ordering`, `exit_signals_sim` | - | n/r |
| 31 | `start_sim::{held_signals_resolve_by_precedence, trapping_child_parent_exit_during_started, parent_shutdown_racing_child_start}`, 4 more | the same three, `linked_exit_macro` | - | n/r |
| 32 | `start_sim::parent_stops_during_child_started` | the same | - | n/r |
| 33 | `start_sim::held_signals_resolve_by_precedence`, `collateral_kill` (2) | the same | - | n/r |
| 34 | `start_sim::group_shutdown_during_start` | the same | - | n/r |
| 43 | `start_contract::tasks_mode::link_and_monitor_inherit_the_parents_group`, `start_scope` (6), `start_sim` (2), 2 more | `start_sim::{parent_shutdown_racing_child_start, parent_stuck_before_d_does_not_delay_member_kill}` | n/r | n/r |
| 44 | `start_sim` (6 races), `link_regression_tests::start_linked_registers_before_async_started`, 2 more | `start_sim` (5 races, targeted); `child_dies_in_started_racing_commit` checks the edge directly when `started()` begins | n/r | n/r |
| 45 | `start_sim::abandon_races_publication`; `start_trace::abandon_after_publication_hands_on_parked_down` | the same race (targeted) | the parked-`Down` trace rejected (targeted) | n/r |
| 46 | `start_sim` (2), `start_races` (2), `start_contract::tasks_mode::names_*` (2) | `start_sim` (2, targeted) | n/r | n/r |
| 47 | `start_sim` (2), `start_contract::tasks_mode` (2) | `start_sim` (2, targeted) | n/r | n/r |
| 48 | `start_sim::parent_stuck_before_d_does_not_delay_member_kill`, `start_scope` (2) | the same race (targeted) | n/r | n/r |
| 49 | `start_sim::ready_commit_races_post_ready_death`, `start_contract::tasks_mode::ready_then_immediate_crash_*` | the same race (targeted) | n/r | n/r |
| 50 | `start_sim::abandon_races_publication`; `start_races::abandoned_timed_out_start_link_kills_a_nontrapping_parent` (targeted) | the same two (targeted) | n/r | n/r |
| 51 | `start_races::concurrent_named_starts_admit_one_holder` (targeted) | invisible (one registry call) | n/r | `two_commits_one_name` |
| 52 | `start_races::{name_reuse_waits_for_the_old_state_drop, name_lookup_finds_the_holder_while_its_state_drops}` (gated destructor) | invisible (one poll) | n/r | n/r |
| 53 | unit `link::tests::reason_precedence_until_death`; `start_races::a_kill_between_the_decision_and_death_keeps_the_decided_reason` (targeted) | invisible (one poll) | n/r | n/r |
| 54 | `start_races::parent_hung_in_drop_*` (an unowned observer: no notice before publication, exactly one after), `start_scope` (2), 3 more | invisible (one poll) | n/r | n/r |
| 55 | `failpoints::a_delayed_timer_task_does_not_extend_the_deadline`, unit `a_decision_after_the_expiry_is_the_timers`, 2 more | `start_sim::timeout_races_ready_commit` (targeted) | n/r | `ready_commit_races_timer` |

After the review of #344 every new patch is caught by at least two
tests. 45 is caught by `start_sim::abandon_races_publication` and the trace
`start_abandon_after_publication_hands_on_parked_down`; under the patch the
trace is rejected by `TraceStart`. 50 is caught by that race and the pinned
`start_races::abandoned_timed_out_start_link_kills_a_nontrapping_parent`.
52 is caught by two gated-destructor tests: a refused reuse and a lookup
that still finds the holder. 53 is caught by its unit test and a real-thread
kill between the decision and D. 25 is caught by
`start_sim::late_timer_task_after_a_ready_commit`, where a busy task makes the
clock creep past the instant before the cancelled timer task runs; PCT
depth 3 did not reach that schedule in 100 runs.

Before the follow-ups (2026-11-11, `cc60801d`, five layers, no K): caught
T 22, S 15, C 6, F 9, V 4; bugs 08 and 20 hung T; F missed every
restart-decision, budget, backoff and exit-reason bug (01-04, 06, 08, 13, 14).
Now all 24 of this matrix are caught by at least one layer and every one by at least two
(15, which used to escape everything, by T, S, C and F; see below). The
panic-injection bugs 37-39 have their own table below.

- **F now catches 22 of 24** (was 9), all but one within 60 s. The new oracles
  (see "Scenario fuzzing") check which children a restart rebuilds (03, 04:
  V1/V2), that every required restart happens or the supervisor fails (08: V5),
  backoff delays in virtual time (06: V6), linked exit reasons (13, and 10
  after the `Normal` case was added: X3), `unlink` (11: X5), cancelled
  timers (21: T1), the `demonitor` flush (15: X2), an exiting observer's
  monitor waiters (17: L7) and intervals that outlive their actor (22: T2).
  19 fell to X3 after 244 s. Still missed: 01 and 02 (see below).
- **01 and 02 are not observable through the public API.** `admit_in_window`
  is only reached after `reserve_retry` has pruned the same window with `>=`
  and checked `RetryBudget::available` with `<`, so the invariant
  `grants in window + reservations <= max` already holds when it runs; a
  looser comparison or window edge there admits nothing the reservation did
  not. Their second check is the Kani harness
  `restart_window_admits_exactly_within_budget` (layer K), which proves the
  function against an independent log and fails under each patch.
- **Single-test catches now have a second, independent check:** 01 and 02
  (Kani), 06 (fuzzer V6), 11 (fuzzer X5), 21 (fuzzer T1). 09 is caught by its
  `sim_test` and by the fuzzer.
- **No hangs from supervisor bugs.** Under 08, T used to hang in
  `failpoints::persistent_factory_failure_exhausts_budget_and_fails_startup`
  (and seven tests queued behind its failpoint lock); with bounded waits
  (`within!`, "Bounded waits" above) 19 tests fail by name in 212 s. 20 still
  hangs T, in the unit test `tasks::actor::tests::backend_blocking_handles_send_and_request`
  inside `concurrency/src/tasks/actor.rs`, which these follow-ups leave
  untouched while that file is being rewritten; the runner now names the test
  that ran past 60 s. Earlier mutation runs show the same pattern for other
  unit tests in `concurrency/src` (`policy_tests`, `nested::*_tests`,
  `tasks::actor::tests` link tests, `child_handle::tests`): they await without
  a deadline and should use one when those files next change.
- **S, C, V** are unchanged in kind; C now also runs the new oracles over the
  seeds and regression inputs, which catches 08, 10, 13, 14, 15, 17, 21 and 22 from committed
  and generated inputs.

**Oracles added for the gaps** (each fails with its bug planted and passes on
`main`; checked with `run.sh`):

| Bug | Oracle | Layers that now catch it |
|---|---|---|
| 01, 02 | Kani `restart_window_admits_exactly_within_budget`, now a runner layer (K) | T, K (was T only) |
| 03, 04 | Fuzzer **V1/V2** (restart decisions): every replacement is required by the slot's own exit and mode, or by an upstream sibling's failure | F, plus T, S, V (was T, S, V) |
| 06 | Fuzzer **V6**: restart delays match the backoff bound for the failure streak in virtual time | F, T, S (was T, S) |
| 08 | Fuzzer **V5** (required restarts); bounded waits in the tests that hung | F, C, T named (was a T hang, S, V) |
| 09 | `nested_supervision::temporary_subtree_failure_is_not_rebuilt` (a `sim_test`) | T, S, C, F |
| 10 | Fuzzer **X3**: a `Normal` peer exit spares a non-trapping actor linked only to it | F, C, T, S (was T, S) |
| 11 | Fuzzer **X5** (unlink): no `Exit` and no linked death after both sides unlinked | F, T (was T only) |
| 13 | Fuzzer **X3** (reason): an actor stopped through a link publishes its peer's reason | F, C, T, S (was T, S) |
| 14 | Fuzzer **X8**: an actor whose only possible stop cause was the driver's `stop`, `shutdown` or `stop_with_reason` on a live actor publishes exactly that reason (instances whose hooks or state destructor panicked are skipped) | F, C, T, S (was T, S) |
| 21 | Fuzzer **T1** (cancel): a cancelled timer delivers no tick due after the cancel | F, C, T (was T only) |
| 15 | Fuzzer **X2** (flush): no `Down` is handled after the driver's `demonitor` of it returned; the minimized input is the regression `down_after_demonitor` | F, C, T (was none in the matrix; see below) |
| 17 | Fuzzer **L7** (monitor waiters): after the leak checks, an observer that exits while monitoring a live target leaves the task count where it was before the observer started. A fixed end-of-run probe, so every input catches it | F, C, T, S (was T, S) |
| 22 | Fuzzer **T2** (stop): a `send_interval` task starts no round after its actor's exit is published (the harness counts clones of the timer message) | F, C, T, S (was T, S) |

**Panic-injection bugs (37-39).** Three patches plant containment bugs on
the paths the [panic injection](#panic-injection) reaches, each run against
C and F (600 s) on the injection branch with the payload-disposal fix (#309),
after a clean baseline (C and F missed, 636,000 executions):

| Bug | Planted fault | C (s) | F (s, oracle) |
|---|---|---|---|
| 37 | A payload destroyed after the death point (queued message, discarded job result or callback) is dropped without containment | - | 9 (L6: not recorded as a cleanup failure) |
| 38 | A fenced job terminal drops `done` and its result in the owner's turn | - | 269 (M: an actor stopped without any cause) |
| 39 | The handler-panic diagnostic calls the subscriber unguarded (a panicking subscriber skips `stopped()`) | 30 (`exploding_panic_payload_keeps_stopped`) | 3 (L5: `stopped()` did not run after a handler panic) |

Bug 15 used to be unobservable: before 0.8 `demonitor` was best-effort ("the
message may still arrive"), so a `Down` after it returned was allowed. Since
0.8 it flushes like OTP's `demonitor(Ref, [flush])` (semantics.md X2,
`monitor/fence.rs`): once it returns, no `Down` of the monitor is enqueued or
handled. The regenerated patch plants the fault in that fence (the waiter is
not woken, and a removed entry is delivered anyway), so the `Down` arrives
whenever the target dies after the `demonitor`, with no race to win. The
fuzzer's X2 (flush) oracle reports it, and its minimized input is kept as the
regression `fuzz/tests/down_after_demonitor.rs` (layer C).

**cargo-mutants** on `link.rs`, `monitor.rs`, `registry.rs` and
`supervision/nested.rs` (60 mutants, full test suite with `failpoints`): 24
caught, 8 timeouts (a disabled link or stop path that hangs a test), 15
unviable, 13 missed. Equivalent survivors: `Default::default()` for
`new_link_table`, `new_trap_exit_flag` and `new_linked_exit_reason` (the same
value), `with_pair`'s order flipped (documented above), `||` to `&&` in the
self-link guards of `register_link`/`unregister_link` (same id and same table
always coincide), `LinkCleanup::drop` (the enclosing `ActorCleanup` completes
links first; this drop is a redundant net) and `parent_runners.len() + 1` to
`* 1` in `nested::add` (only a `lifecycle-trace` slot index). The four
meaningful survivors in `nested.rs` (`resolve` with `&&` to `||`, and the
adapter's `Drop` deleted or with its own-entry check inverted) are killed by
`nested::resolve_and_drop_tests`. All of `monitor.rs` and `registry.rs` was
caught.

`supervision.rs` and `supervision/{child,state,builder,run,nested}.rs` (369
mutants, run against the supervision-focused tests only, with `failpoints`:
`--lib` and the `supervision`, `supervision_strategies`,
`supervisor_policies`, `nested_supervision`, `failpoints`,
`execution_groups` and `supervision_races` binaries, so a survivor here may
still die under the full weekly run): 206 caught, 20 timeouts, 81 unviable,
62 missed, two of them caught only on the simulator. Before the tests below it
was 195 caught, 20 timeouts, 81 unviable, 73 missed, and two of those
"caught" were false: `stop_turn` to `false` and `SupervisorBuilder::trace_id`
to `1` were each failed only by a flake of
`supervision::transient_startup_timeout_retries_after_actual_cleanup` (its
20 ms `startup_timeout` also bounds the first start, which a loaded host can
miss). Earlier rounds killed
`jitter_seed` with `^` to `|` and `RetryBudget::available` with `<` to `<=`
with unit tests.

```bash
cargo mutants -p spawned-concurrency --features failpoints \
  -f concurrency/src/supervision.rs -f 'concurrency/src/supervision/*.rs' \
  -C --lib -C --test=supervision -C --test=supervision_strategies \
  -C --test=supervisor_policies -C --test=nested_supervision \
  -C --test=failpoints -C --test=execution_groups -C --test=supervision_races
```

Passing the test targets with `-C` rather than after `--` also limits what
each mutant builds, which keeps the run near an hour on a shared host.

Killed by deterministic tests (in `supervision/guard_tests.rs` unless noted):

| Survivor | Test |
|---|---|
| `View::finish_unless_recovering`: `!failed` deleted, `>` to `<`, `\|\|` to `&&` in the state choice | `finish_unless_recovering_yields_only_to_a_newer_round` |
| `Core::fail_as_kind` emptied (a controller task that fails outside its own panic boundary) | `escaped_controller_failure_fails_the_tree` |
| `ShutdownUnit::stop_remaining` emptied, `ShutdownUnit::is_done` to `false` | `stop_remaining_signals_every_child_at_once` |
| `Core::start_error`: the `Cleanup` arm deleted, the rollback filter `!=` to `==` | `start_error_separates_the_cause_from_rollback_failures` |
| `run_recoveries`: the `admission_closed` arm of the cleanup wait deleted (a stop during a round became a stuck cleanup) | `stop_during_round_cleanup_is_not_a_cleanup_failure` |
| `run_child`: the `stop_turn` kill guard to `true` (a self-exiting child with a stuck cleanup was killed); `View::mark_stuck` emptied | `self_exit_with_stuck_cleanup_is_not_killed` |
| `run_child`: the `stop_turn` kill guard to `false` (the stop turn's kill after `shutdown_timeout` skipped) | `stop_turn_kills_a_child_whose_cleanup_outlives_shutdown_timeout` |
| `run_child`: `state != Failed` to `==` (a stuck cleanup's late exit moved the snapshot back to `Stopping`) | `failpoints::stuck_cleanup_stays_failed_after_the_late_exit`, held at `child.before_cleanup_join` |
| `run_child`'s non-restart exit: `== OneForOne` to `!=`, `!gate.is_open()` to `gate.is_open()` (a OneForAll child retired while a round was assigned to it) | `supervision_races::deferred_stop_serves_a_round_assigned_before_the_decision_over_seeds`; simulator only (about 1 seed in 4 hits the window), so a default-build run still lists these two as missed |

`Core::close_admission`, `Core::cancel_unready_startup`, `Core::stop_remaining`
and `Supervisor::stop` emptied were caught only by a test timing out; the
tests above, `close_admission_closes_the_gate_without_taking_the_stop_turn`
and `cancel_unready_startup_cancels_only_before_readiness` now fail on them
at once (cargo-mutants may still report a timeout, since other tests in the
same binary hang). `View::settled` emptied survives this test set but is
caught by `otp_exit_signals::start_returns_its_error_after_rollback`.

Equivalent in a default build (57): `lifecycle-trace` event arguments and
cfg-gated trace code (`exit_class`; the `+ 1` slot, round and count indices
in `run_supervisor_body`, `run_recoveries`, `run_child`, `request_recovery`,
`reserve_retry`, `retry_under_gate`, `RetryReservation::drop` and
`SupervisorBuilder::add`'s `trace_index`; `Core::cohort`; the `Close` and
`ShutdownDeadline` conditions in `close_admission`, `cancel_unready_startup`
and `stop_remaining`; `trace_id`; the `LoopTop`, `SelfExit`, `StartupFailed`,
`BackoffDone`, `Attempt`, `Decide` and `DeferExit` conditions in
`run_child`), logging (`log_failure_once`, the `generation > 1` restart log),
and two that are equivalent by logic: `generation.is_none() && was_retry` to
`||` (it only drops a reservation that `retry_under_gate` already released)
and `OneForOne || !gate.is_open()` to `&&` (with the gate closed both paths
retire the child).

Two remain, and catching either needs a pause that no hook provides. In the
stop turn, `finished || child.done()` to `&&`: the child would have to finish
between its deadline firing and the check, and `rt::timeout` polls the wait
before the deadline, so not even the simulator interleaves it. In
`run_child`'s publication guard, `r.meta.id > last_recovery` to `<`: a
generation that turns ready after a newer round was assigned to it but before
the coordinator stops it. `current()` already refuses that generation through
its scope token, so only a transient snapshot and the `BecomeReady` trace
flag would show it; a generation held in `started()` instead never turns
ready, because the round's stop is held behind `started()`.

## Kani proofs of supervisor arithmetic

[Kani](https://model-checking.github.io/kani/) checks every input, not samples,
for small pure functions the supervisor depends on. The harnesses live in
`concurrency/src/kani_proofs.rs` behind `cfg(kani)`, so normal builds never see
them. Kani cannot run async code or threads; the supervisor calls the same pure
helpers (`Backoff::bound`/`delay`, `jitter_seed`, `admit_in_window`,
`RecoveryQueue::select`/`request`) that the harnesses check.

```bash
cargo install --locked kani-verifier && cargo kani setup   # once
cargo kani -p spawned-concurrency                          # all harnesses
cargo kani -p spawned-concurrency --harness backoff_jitter_stays_in_range
```

| Harness | Proves | Bound | Time |
|---|---|---|---|
| `backoff_bound_is_capped` | Pre-jitter bound in `[initial, maximum]`, first retry waits `initial`, no panic | Any `Duration`s, any `u32` failures (Kissat) | 1.4 s |
| `backoff_delay_without_jitter_is_bound` | No jitter: `delay == bound`, stream not advanced | Sub-second configs | 1.4 s |
| `backoff_bound_is_monotone_whole_seconds` | Bound non-decreasing in failures | Whole-second configs (any `u64` s) | 4.0 s |
| `backoff_bound_is_monotone_subsecond` | Same | Sub-second configs | 1.2 s |
| `jitter_draw_stays_in_range` | Draw in `0..=nanos`, no panic (incl. 0 and `u64::MAX`) | All `u64` | <0.1 s |
| `jitter_draw_reaches_both_ends` | Both ends of the draw range reachable | All `u64` | 0.7 s |
| `jitter_clamp_stays_within_bound` | `u64` clamp never exceeds the true nanosecond count | Any `Duration` | 46 s |
| `jitter_conversion_stays_within_bound` | Draw converted back to `Duration` stays within bound | Sub-second bounds | <0.1 s |
| `backoff_jitter_stays_in_range` | End to end: jittered delay `<= bound <= maximum`, no panic | Sub-second configs, any failures and stream | 1.6 s |
| `backoff_jitter_zero_bound` | Zero `initial` jitters to exactly zero, no panic | Any `maximum` | 0.1 s |
| `jitter_seed_is_injective_in_seed` | Distinct seeds give distinct per-child streams | Names up to 4 bytes | 1.3 s |
| `restart_window_admits_exactly_within_budget` | Admit iff fewer than `max` admissions inside the window, checked against an independent log | `max <= 2`, window <= 255 ns, 3 non-decreasing stamps (Kissat) | 5.6 s |
| `recovery_rounds_are_fresh_and_monotone` | Round ids nonzero and strictly increasing, coverage never moves back, stale requests rejected, rounds clear what they cover | 3 children, 4 request/select steps, either strategy | 7.2 s |

The config domain is what `SupervisorBuilder` accepts (`initial <= maximum`).
The proofs kill the surviving cargo-mutants in this code: `nanos + 1` to
`- 1`/`* 1` (overflow / remainder by zero at a zero bound) and the seed `^` to
`|`/`&` (seed collision). Mixed seconds-and-nanos monotonicity and a deeper
restart window (`max <= 3`, 5 stamps) time out after 5 minutes; they are kept
behind `cfg(kani_slow)` (`RUSTFLAGS="--cfg kani_slow" cargo kani ...`).
Symbolic `Duration` multiplication and `u64` division over the full domain is
the expensive part, which is why some harnesses split the domain.
Not proved: `ChildSnapshot::generation` is a `u64` incremented once per start
attempt and recovery ids use `checked_add`; neither can wrap before 2^64
attempts or rounds (about 584 years at one per nanosecond), so the harnesses
start from the real initial values and do not explore exhaustion. The
`changed` watch counters use `wrapping_add` but only signal a change; their
values are never compared. Times are from Kani 0.68 on an Apple M-series
laptop; CI pins the same Kani version (`.github/workflows/kani.yml`).

## Failpoints

With the `failpoints` feature (off by default; the sites compile to nothing
otherwise, and CI checks a default release binary contains no failpoint strings
or symbols) Spawned's own lifecycle code has named fault-injection sites, in the
style of FoundationDB `BUGGIFY` and etcd `gofail`. Tests configure a site at
runtime through `spawned_concurrency::failpoints`:

```rust
let _scenario = FailScenario::setup(); // serializes tests, clears sites on drop
failpoints::configure("child.factory", FailPoint::new(Action::Error).times(3))?;
failpoints::configure("supervisor.before_restart", Action::Delay(Duration::from_millis(300)))?;
failpoints::configure("registry.before_register", FailPoint::new(Action::Error).probability(0.2))?;
```

Actions are `Off`, `Panic`, `Error` (only at sites with an error path),
`Delay(d)` (async sleep at async sites, thread sleep otherwise) and `Yield`;
`probability(p)`, `skip(n)` and `times(n)` refine when a site fires, and
`stats(site)` reports hits and fires. Probabilities draw from a per-site
generator derived from one seed; `FailScenario` reads `SPAWNED_FAILPOINTS_SEED`
and prints the seed when a test fails. Configuration is process-global.

| Site | Error path | Models |
|---|---|---|
| `actor.before_started` | no | Failing or slow `started()` (tasks and threads) |
| `actor.after_started_before_ready` | no | Owner shutdown racing a managed actor's readiness |
| `actor.before_stopped` | no | Failing or slow `stopped()` (tasks and threads) |
| `child.factory` | yes | Failed, panicking or slow child construction |
| `child.after_ready_before_publish` | yes | Stop or recovery racing publication of a ready generation |
| `child.before_cleanup_join` | no | Slowly scheduled controller before its cleanup deadline |
| `supervisor.before_restart` | no | Stop racing a restart decision; controller panic |
| `supervisor.during_backoff` | no | Stop racing the retry after backoff |
| `shutdown.before_stop_child` | no | Supervisor stop turn consuming its deadline |
| `system.shutdown_before_target` | no | System shutdown coordinator consuming its grace |
| `system.group_start` | yes | Group construction failure after runtimes were built (rollback) |
| `system.reserve` | yes | Placement failure (`SystemError::Capacity`) |
| `registry.before_register` | yes | Shutdown racing managed name registration |
| `registry.before_unregister` | no | Slow removal of an owned name before a replacement starts |
| `actor.at_death` | no | An external reply racing the death point after `NoProc` is observable (tasks and threads) |
| `actor.exit_before_deliver` | no | A cloned context's exit signal racing its sender's death (tasks and threads) |
| `link.before_install` | no | Peer exiting while a link is installed (tasks and threads) |
| `monitor.before_install` | no | Target exiting while a monitor is installed (tasks and threads) |
| `job.emit_due` | no | A scheduled `emit_at` coming due during the owner's exit: its payload is held until every caller is answered (`emit_due_during_exit_*`) |
| `disposal.item` | no | A disposal worker delayed before an item the deadline service handed off, so the owner's exit begins first: the payload is held until the death point (`disposal_trace`: `a_payload_handed_off_before_exit_waits_for_the_death_point`) |
| `disposal.batch_serial` | yes | Error: the deadline service's batch runs serially on one worker (the shared-batch bug); its recorded trace must be rejected (`disposal_trace`, negative control) |
| `disposal.keep_alive` | yes | Error: idle disposal workers retire after 5 ms, so the trace covers `Retire` and later starts (`disposal_trace`) |
| `job.native_worker_unused` | no | Threads mode: the parked thread of a dropped, unused blocking-job permit held at its exit; the native slot is already back (`an_unused_permit_returns_its_slot_without_its_thread`) |
| `reply.close_upgraded` | no | The death point's close holding an already-answered slot while its caller drops the receiver: the unread reply is destroyed only after every caller is answered (tasks and threads) |
| `reply.recv_parked` | no | Handshake: a blocking `recv()` is parked, so only a notification wakes it (discharge notifies parked receivers before any waker; tasks and threads) |
| `watchdog.before_cas` | yes | Error: a kill-capable watchdog waits between its read of the activity word and its fenced-kill CAS until the observed turn has ended (bounded handshake): the CAS fails, nothing is killed (`watchdog_kill_trace`: `the_end_swap_wins_the_race`) |
| `monitor.down_before_dispatch` | no | `demonitor` on another thread returning while the monitor's `Down` is in dispatch: it is flushed (tasks and threads) |

`tests/failpoints.rs` drives every site (the `disposal.*` sites are driven by
`tests/disposal_trace.rs`) and checks invariants through public
APIs: restarts follow the budget (generation count equals injected failures
plus started actors), a stop during a restart or publication window starts or
publishes nothing, shutdown reports at its deadline and later completes,
discarded generations are stopped, and registry entries never outlive their
owner.

```bash
cargo test -p spawned-concurrency --features failpoints --test failpoints
```

Panics injected into the supervisor coordinator (`shutdown.before_stop_child`)
and the system shutdown coordinator (`system.shutdown_before_target`) are
reported (`ShutdownReport::failure`, `coordinator_failures`) and followed by an
emergency stop-and-join, and a child whose supervisor fails during initial
placement ends `Failed` deterministically. Before v0.7.1 these were ignored
known-gap tests.

## Native integration matrix

The shared actor scenarios, controlled failure windows, history checker,
delivery simulation, payload stress, synchronous trapped-exit macro and native
timer/resource-cleanup cases compile with `--no-default-features`. Async
variants are gated inside those suites. CI checks required test names in the
native test inventory so a file-wide async gate cannot silently remove them.
Tokio is still a dev dependency of the test harness; the isolated thread-only
example/dependency-graph check verifies the library's Tokio-free build.

```sh
cargo test --locked -p spawned-concurrency --no-default-features --features threads,metrics
cargo test --locked -p spawned-concurrency --no-default-features --test payload_stress -- --ignored
```

## Client compatibility

`.github/workflows/client-compat.yml` builds and tests the two production
clients, [ethrex](https://github.com/lambdaclass/ethrex) and
[ethlambda](https://github.com/lambdaclass/ethlambda), against the spawned
commit under test. CI defaults to ethrex's `spawned-v0.9-full` and ethlambda's `spawned-v0.9` port branches for this breaking release (pinned to a spawned git rev until 0.9.0 is published; ethrex's `spawned-v0.9` is the smaller port of its `main`); one GitHub-hosted job per client checks it out next to spawned.

`.github/scripts/client-compat-patch.sh` points the client at the local
checkout without editing its manifests. It reads where the client's
`Cargo.lock` takes `spawned-concurrency` from (crates.io or a git URL), appends
a `[patch.<that source>]` section for `spawned-rt`, `spawned-macros`,
`spawned-concurrency` and `spawned-test` to the client's `.cargo/config.toml`,
re-locks those four packages and fails unless `cargo metadata` resolves every
`spawned-*` package to the local path (an unused patch is only a warning in
cargo). With a crates.io source the local version must satisfy the client's
requirement: a pre-release suffix on main (`0.7.2-dev`) is stripped in the CI
checkout so `^0.7.1` matches, and a different `0.MINOR` fails with a message
saying the client must move first. A git source carries no version requirement.

The gates (`.github/scripts/client-compat-gates.sh`) use the client's own
`rust-toolchain.toml` and never set `RUST_MIN_STACK`. ethrex runs in debug
(line-tables-only debuginfo, which leaves stack frames unchanged); ethlambda's
tests run under its `release-fast` profile, the only one its suite supports (in
plain debug its rpc fixtures overflow `u8` arithmetic, unrelated to spawned).
In debug, test
threads keep the default 2 MiB stack, which is how the pre-0.7.1 ethrex stack
overflow was found. Every gate runs even after a failure; the job summary has a
table of gate, result and duration, and failed jobs upload the gate logs, the
patched `Cargo.lock` and `.cargo/config.toml`.

| Client | Gates |
|--------|-------|
| ethrex | `cargo check --workspace --all-targets`; clippy `-D warnings` with `--all-targets` on the workspace members that depend on spawned (found with `cargo metadata`); `cargo test -p ethrex-p2p`; the `p2p::` and `rpc::` groups of `ethrex-test`'s `ethrex_tests`; `ethrex-rpc` and `ethrex` lib tests |
| ethlambda | `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace --profile release-fast --no-fail-fast` |

It runs nightly, on every push to main, and on a pull request only while it
carries the `client-compat` label (adding the label starts a run; later pushes
rerun it). To run it by hand, or against another client branch:

```sh
gh workflow run client-compat.yml --ref <branch> \
  -f ethrex_ref=spawned-v0.9-full -f ethlambda_ref=spawned-v0.9
# Same gates against the spawned the client pins, without the patch:
gh workflow run client-compat.yml --ref <branch> -f baseline=true
```

When a gate fails, first run it with `baseline=true`: if it fails there too,
the failure is the client's (or already in the released spawned), not the
change under test. When a spawned change needs a client change, push the client
change to the corresponding port branch, dispatch the workflow with that
ref, and land the spawned PR once both are green. Move the client ports to
their long-lived draft PRs after publication; those client PRs are never
merged from here.

## Soak harness

Seconds-long tests cannot see a leak of a few bytes per restart; production
can (ethrex's mailbox leak grew 1.5 GB a day). `concurrency/benches/soak` runs
hours of seeded actor churn and fails when a resource grows. It is a
`harness = false` bench, so `cargo test` never builds or runs it; the
`--all-targets` clippy job keeps it compiling. It needs Linux (`/proc`).

```sh
# on fede, from the repository root; release build with line tables
CARGO_INCREMENTAL=0 CARGO_PROFILE_BENCH_DEBUG=line-tables-only \
  nice -n 19 cargo bench -p spawned-concurrency --features metrics --bench soak --no-run
nice -n 19 taskset -c 26-29 target/release/deps/soak-<hash> \
  --duration 4h --seed 1 --out ~/spawned-work/soak/out/release-4h
```

`cargo bench ... --bench soak -- --duration 4h --seed 1` also works. Options:
`--duration` (`4h`, `10m`, `1h30m`), `--seed`, `--sample` (default: duration
/ 360, between 1 s and 10 s), `--warmup`, `--lanes` (async lanes, default 4),
`--workers` (Tokio workers, default 4), `--out`, `--config` (default
`concurrency/benches/soak/thresholds.toml`) and `--inject-leak`. Exit code 0 is
PASS, 1 FAIL, 2 a usage error.

**Workload.** Four async lanes and one threads-mode lane each pick scenarios
from a seeded RNG until the duration ends; every scenario checks its own
outcome (exit reasons, replies, Down and Exit counts, registry contents) and
a scenario stuck for 60 s is an error. The scenarios: start, request and end
(crash, stop or `Shutdown`) actors on each backend (Async, Blocking, Thread)
and in threads mode; managed actors on a long-lived async group and thread
group with owned registrations; supervisors with each strategy, and nested,
crashing children and waiting for the replacement generation; links (trapped,
propagated, `start_linked`, unlink); monitors (demonitor, monitoring a dead
actor, the watcher dying first); `send_after` and `send_interval` cancelled,
fired or live at stop; unmanaged registry register, duplicate and unregister;
requests that time out, are dropped mid-flight or hit a stopped actor;
finite and endless stream listeners; a whole `ActorSystem` with running
actors and a supervisor shut down; and bursts of 1,000 to 21,000 messages
drained or discarded at stop. The seed fixes each lane's scenario sequence and
parameters; thread interleavings are not reproducible. A 10-minute run on fede
starts about 1.7 million actors, so a 4-hour run executes every path millions of
times.

**Measurements**, one CSV row (`samples.csv`) per sample interval, plus a
`phase` column (`baseline`, `warmup`, `steady`, `quiesce`):

| Column | Source |
|---|---|
| `rss_mb` | `VmRSS` in `/proc/self/status` |
| `heap_mb` | live heap bytes from a counting global allocator installed in the harness binary only |
| `threads`, `fds` | entries in `/proc/self/task` and `/proc/self/fd` |
| `tokio_tasks` | `RuntimeMetrics::num_alive_tasks()` of the harness runtime |
| `registry` | `registry::registered().len()` |
| `actors_live` | harness actor states constructed and not yet dropped (started minus fully stopped) |
| `actors_active`, `mailbox_depth`, `handlers_active`, `requests_active` | spawned's own `metrics` gauges |
| `reply_slots_alive` … `timers_alive` | spawned's retained-structure gauges (GUIDE, "Retained internal structures"): reply slots, tokens, `PendingReplies` entries, reply registries, deadline heap and service entries, service owners, jobs, monitors, link records, names, timers |
| `disposal_queue_entries`, `disposal_workers_alive`, `disposal_workers_idle` | the disposal worker pool's queue and workers (same GUIDE section); idle workers retire within the quiesce timeout |
| `actors_started`, `scenarios`, `errors` | progress counters (not judged) |

Framework-internal `ActorRef` and `Context` clones are not countable through
public APIs; a leaked one keeps its actor's shared state and mailbox alive, so
it shows in `heap_mb` (and LeakSanitizer covers them at process exit, see
[leak tests](#leak-tests-and-leaksanitizer)).

**Pass/fail** (`thresholds.toml`, every value documented there). The run
first primes every scenario once and lets the runtime settle, then takes the
baseline. After warm-up (a quarter of the run, at most 30 minutes) each series
gets a least-squares slope per hour: RSS over every sample, the other series
over their floor (the minimum of each of about 20 consecutive windows), since
counts swing with the workload and a leak raises the floor. A series fails
when the slope is above its limit *and* at least 3 standard errors above zero,
so short noisy runs do not fail but a steady leak does, and when the growth
it implies over the steady window exceeds a small floor (`growth.*`: 8
threads, 5 tasks or actors, 4 MiB RSS, 1 MiB heap, 0 registry entries), so a
bounded pool adding a few threads in a short run does not fail either. Limits: RSS 16 MiB/h,
heap 4 MiB/h, threads, fds and registry 2/h, Tokio tasks, live actors and the
active-handler and request gauges 10/h, mailbox depth 100/h. At the end the lanes
stop, the long-lived system shuts down, and within 60 s every count must
return exactly to its baseline and the heap to within 8 MiB of it (RSS is not
checked here: the allocator keeps freed pages). Any scenario error, a stuck
lane or an incomplete system shutdown also fails the run.

**Reading the results.** `summary.txt` (also printed) has the verdict, the
first scenario errors, a table with each series' baseline, steady maximum,
final quiesce value, slope ± standard error, limit and the two checks, and
the run count of every scenario. A `trend` FAIL with a clean `settle` usually
means growth that is released on shutdown (an unbounded cache or queue); a
`settle` FAIL means something outlived everything that owned it. Plot the
CSV columns against `elapsed_s` to see when growth starts. A real leak gets a
minimal repro and a failing test, never a raised threshold.

**Negative control.** `--inject-leak registry,arc,task` (or `all`) plants
known leaks: one in four unmanaged registry names is never unregistered, every
supervised (re)start leaks a 4 KiB `Arc` and an actor-state token, and every
supervisor episode leaks a pending Tokio task. A 3-minute run with `all` must
FAIL on `registry`, `heap_mb`, `actors_live` and `tokio_tasks`; run it after
changing the harness or the thresholds.

```sh
nice -n 19 taskset -c 26-29 target/release/deps/soak-<hash> \
  --duration 3m --seed 1 --inject-leak all --out ~/spawned-work/soak/out/self-test
```

Runs are by hand only: no schedule. Run a 4-hour soak before each release
([release checklist](#release-checklist)).

## Client qualification

The soak harness churns spawned alone; client qualification runs the two
production clients on a release candidate for a day or two on a real network.
`benchmarks/qualification/` is the checked-in harness, consolidated from the
hand-built canaries of 0.7.x and 0.8.0 (the ethlambda 24 h paired canary, the
combined 0.8.0 canary and the ethrex 48 h memory run), so every release runs
the same test with the same thresholds.

**What one run does.** `qualify.py build` clones the client, checks out the
candidate (a commit, branch or `pull/<N>/head`) and the control (the client's
`main`), and builds both in release with `CARGO_INCREMENTAL=0` and the
client's own `rust-toolchain.toml`; the target directory is deleted afterwards.
With `SPAWNED_REV` the candidate is pointed at that spawned commit by
[`client-compat-patch.sh`](#client-compatibility), so the same version rules
apply. It then checks the candidate contains **exactly one spawned**: one
`spawned-concurrency` in `Cargo.lock`, and one spawned source root among the
panic-location paths embedded in the binary (crates.io `spawned-concurrency-X/`,
git `checkouts/spawned-*/<rev>/` or a local path). The 0.8.0 canary's first
ethlambda build passed every test with spawned 0.5.0 linked next to 0.8.0
through `ethrex-p2p`; that binary fails this check.

`qualify.py launch` runs the preflight (ports free, disk, binaries, a fault
hook in the candidate) and starts the controller detached with `setsid`; the
nodes run in a tmux session named after the run directory. The plan:

1. start control and candidate side by side on the same host (ports
   `prefix * 10000 + base`, control prefix 1, candidate 2; ethrex nodes each
   get their own Lighthouse), wait until their APIs answer;
2. warm up (`WARMUP_S`, 15 min); with `WAIT_SYNC=1` also wait until every node
   is synced for 10 probes in a row;
3. paired shutdown cycles: for each of `TERM INT TERM INT TERM INT`, stop
   control then candidate with that signal, restart both, wait 120 s; each stop
   is bounded (`STOP_TIMEOUT_S`, 40 s, then SIGKILL) and recorded with the
   elapsed time, exit code and the client's logged shutdown time;
4. fault injection on the candidate (`ETHLAMBDA_FAULT_INJECTION` /
   `ETHREX_FAULT_INJECTION`, SIGUSR1 crashes a supervised actor): three
   spaced crashes that must each log a supervised restart (and, for ethlambda,
   the HTTP API must answer again), then a burst that must exhaust the restart
   budget and log a give-up; then the candidate restarts clean;
5. soak to `DURATION_S` after launch (or after sync with `SOAK_ANCHOR=sync`),
   with jemalloc heap profiles every `HEAP_EVERY_S` when `HEAP_PROFILE=1`;
6. bounded stop of everything, a final sample, and the analysis.

A sampler records every `SAMPLE_S` (30 s): per node CPU, RSS (anon/file),
threads, fds, head, sync distance, peers, API health, datadir size and the core
spawned counters (`results/samples.csv`); every `spawned_*` series in long
form (`spawned_metrics.csv`); host RAM as the operator sees it (MemTotal -
MemAvailable), `/proc/meminfo` and the anon RSS of every other process, since
the host is shared (`host.csv`); and the full `/metrics` every 10 minutes.
With `HEAP_PROFILE=1` (ethrex), the build adds `jemalloc_profiling` and line
tables, `patches/ethrex-jemalloc-stats.patch` adds jemalloc's counters to the
samples, and the summary attributes heap growth between profiles to RocksDB,
the client, spawned, Tokio or other code by the first non-allocator frame.

**Pass/fail** (`results/SUMMARY.md`, `results/verdict.json`; `qualify.py
analyze` reruns it any time). The soak window starts `SETTLE_S` (1 h) after
the soak began, on the process that ran the whole window. The run FAILs on:

| Check | Fails when |
|---|---|
| single spawned version | the candidate binary or lock holds a second spawned |
| bounded shutdown | any candidate stop needed SIGKILL |
| fault injection | an expected restart or give-up was not logged, or the API did not come back |
| panics outside injected faults | any panic line in a candidate log, excluding the fault-phase process after the phase began |
| unexpected exits | the candidate exited without being stopped (the run stops early) |
| RSS drift | paired: candidate RSS slope more than 10 MB/h (or 10% of the control's slope, if larger) above the control's; alone: above 25 MB/h |
| fd slope | paired: candidate fd slope more than 5/h (or 10% of the control's) above the control's; alone: above 5/h |
| sync distance | under 99% of samples within 2 slots (ethlambda) or 2 blocks behind the CL (ethrex), unless within 1 point of the control |
| API answers | under 99% of samples |
| spawned counters | `messages_rejected` not explained by the control (paired: the candidate's count is improbable at the control's per-message rate, binomial P < `TH_REJECTED_P` = 0.05; alone, or a control without usable counters: above `TH_REJECTED`, 0); any `handlers_panicked` (fault process excluded); any `requests_timed_out` in the soak window; missing spawned metrics fail too |

Trends on windows shorter than `MIN_TREND_S` (1 h) are reported but not
judged. Every threshold is a `TH_*` setting. A run stopped early (STOP file,
disk guard, a candidate crash) is INCOMPLETE, never a pass. The comparison is
the client's port against its `main`, so a difference can be the client's
change as well as spawned's; a failure is investigated, never waved through by
raising a threshold. Calibration on the 0.8.0 ethlambda canary: both nodes had
an fd slope of about +19/h (the client's own growth) and RSS slopes of -1.5 and
-5.9 MB/h, which pass the paired checks.

**Rejected messages.** `messages_rejected` counts sends refused with `NoProc`:
the target was already past its death point (or its mailbox closed). It is not
a lost reply or a framework fault: a send admitted before the death point and
dropped there is counted as `messages_discarded`, one after it as rejected, on
0.8.0 and 0.9 alike (`concurrency/tests/metrics_send_after_death.rs`). A client
that sends to actors which die concurrently produces rejections at a low rate
on any spawned. ethrex does: it spawns one RLPx `PeerConnectionServer` per
dial or inbound connection (about 20 k an hour on hoodi), and its senders take
the connection's handle from the peer table and send later. The tx
broadcaster sends `Transactions` / `NewPooledTransactionHashes` to a snapshot
of connected peers, and the tx refetch path sends `enqueue_tx_requests` to an
alternate peer's connection; a connection that closed in between refuses the
send, and ethrex logs it at `debug` and drops that best-effort gossip. The
same race exists on ethrex `main` with spawned 0.8.0. The 0.9.0 ethrex 48 h unpaired run had 3 rejections in
137 M handled messages (966 k connection actors spawned) and failed the old
absolute-zero rule. So the count is judged against the control: with both
nodes' rejections, the candidate's share is binomial with p its share of
handled messages if both reject at the same per-message rate; a share that
improbable (P < `TH_REJECTED_P`) fails. A handful of events cannot tell the
rates apart (3 against 0 at equal shares is 12.5% likely; 5 against 0 fails),
which is why each rejection must still be explained. An unpaired run keeps the absolute
rule; a failure there is resolved by a paired run of the same candidate, never
by raising `TH_REJECTED`. A rejection still has to be explained: name the
message and the target (a temporary log in `admit()` with
`std::any::type_name` of the actor and message, as used for the 0.9.0 ethrex
investigation, does it without changing behaviour).

```sh
H=benchmarks/qualification        # a spawned checkout on the qualification host
D=~/spawned-work/qual-ethlambda-0.9.0
python3 $H/qualify.py init $D PRESET=ethlambda-paired-24h \
  CANDIDATE_REF=pull/783/head SPAWNED_REV=<release commit> \
  BUILD_ENV=$D/build.env PUBLIC_IP=<host address>
python3 $H/qualify.py build $D
python3 $H/qualify.py launch $D
python3 $H/qualify.py status $D   # any time
python3 $H/qualify.py stop $D     # bounded early stop (or: touch $D/STOP)
```

Presets: `ethlambda-paired-24h`; `ethrex-memory-48h` (the ethrex port next to
ethrex `main`, each with its Lighthouse, 48 h after sync, heap profiles every
4 h, no cycles or faults; needs `LIGHTHOUSE_BIN` and disk for two hoodi node
pairs, about 110 GB each: a synced pair can be copied for the second node and
passed in `DATA_CONTROL` / `DATA_CANDIDATE`, after deleting the copy's
`ethrex/<network>/node.key` and `lighthouse/beacon/network/{key,enr.dat}` so
the two nodes have different identities; paired since 0.9.0, so rejected
messages are judged against the control); and
`smoke` (every phase shortened to 45 minutes; a harness check, not a
qualification). Run `qualify.py --help` and see `DEFAULTS` in `qualify.py` for
every setting. Host-specific values (`BUILD_ENV` with `LIBCLANG_PATH` or
OpenSSL paths, `PUBLIC_IP`, an existing datadir in `DATA_CANDIDATE`) are given
per run and never committed. jwt secrets and node keys are generated per run
under `$D/secrets` (mode 0600) unless given. The harness never deletes or
regenerates chain data, and never installs cron, systemd or any schedule:
every run is started by hand.

## Performance gate

Robustness features must add no cost on the default path, and a performance
regression on the hot path is a release blocker. Two checks share one driver,
`benchmarks/hotpath/driver.rs`: async burst (every `request()` enqueued
before the first reply is awaited), sequential and 16-task `request()`, a
foreign thread blocking on each `request()`, `send` from one and two
producers, and the threads-mode burst (four requesters), sequential requests
and sends. Three Ethrex-shaped cases need no chain data: `ethrex_fanin` (eight
connection-like producers sending frames from 64 B to 16 KiB to one actor
whose queue runs deep), `ethrex_lease` (sixteen callers taking and returning
eight request slots from a peer-table actor, retrying when none is free) and
`ethrex_reads` (requests waiting behind a writer's sends); the single-thread
`async_ct_ethrex_*` variants are in the gate. They are the per-PR tier of the
Ethrex workloads (ROADMAP priority 6); Ethrex nodes and chain data stay in
`benchmarks/qualification`. `benchmarks/hotpath.py` copies the driver into both trees, so the
base and the head run the same workload; it uses only APIs that are stable
across releases (`#[actor]` handlers, `request()`, `send()`).

**CI: instruction counts** (`perf-gate` workflow, every PR and the merge
queue). Wall-clock numbers on shared runners are too noisy, so the gate counts
instructions with callgrind. Each benchmark runs at two sizes (2,000 and 6,000
operations); instructions per operation is the difference divided by the
extra operations, so process start, runtime and actor setup cancel, and the
gate takes the median over run pairs. Every measured binary is built with one
codegen unit: with the default sixteen, how generic code is split across
units changes with unrelated code size, and with it which futures are
inlined, which moved the same workload by up to ±5% between builds (more
than the budget). Only deterministic benchmarks are
gated: the async ones on a Tokio current-thread runtime (`async_ct_*`: burst,
sequential and 16-task `request()`, `send` from one and two producer tasks;
identical counts run to run, three pairs) and threads-mode sequential
`request()` (a lockstep pair of threads, nine pairs). Valgrind runs one guest
thread at a time, but a thread blocked in a syscall lets the other run, so
the host scheduler decides how the requester and the actor interleave, and
how often they spin, park and wake. On an idle machine, such as the CI
runner, a woken thread finds a free CPU at once and the count repeats (run
pairs within 0.05%). Under load it does not: on fede (load average 40-80 on
30 CPUs) run pairs spread 5-6%. In twenty gates there (two sets of ten)
the median of nine pairs the gate now uses kept the change against an
identical base within -0.8% to +1.4% and against v0.8.0 within -0.2% to
+1.6%. On the same samples the old median of three reached +3.8% against
the release, a false failure.
Two other fixes were tried and rejected. The minimum over runs, on the
theory that contention only adds instructions, moved -1.6% to +3.5%, one
false failure: the noise is in both sizes, so the difference of the minima
is not a lower bound. Pinning each run to one CPU gave 1.5% spreads on
loaded fede but 10% on the CI runner, where every hand-off then depends on
wakeup preemption. On a multi-threaded runtime, or with free-running OS-thread
producers (threads-mode burst and `send`), how often actors park and wake
changes from run to run (up to ±20% instructions), so those run only in the
wall-clock check. The gate fails when any benchmark's instructions per operation grow
more than 3% over the merge base (`--threshold`, or `HOTPATH_THRESHOLD` in the
workflow).

A per-PR budget alone lets regressions add up: ten PRs at +2.5% each all pass.
So the same job also measures the last release tag (`git describe --tags
--abbrev=0 --match 'v*'`) with the same driver and harness, and fails when
any benchmark grows more than 3% over that release (`--release`,
`--release-threshold`, or `HOTPATH_RELEASE_THRESHOLD`): the cumulative budget
for a release cycle. A PR that is under 3% on its own can still fail because
of earlier PRs; then the fix is to win back instructions on that path, not to
raise the threshold. A deliberate cost (a new guarantee on the request path)
is argued in the PR and the release budget is reset only by tagging the next
release. The release binary is built once per release, driver and toolchain:
pushes to main build it into the Actions cache (`hotpath.py build-release`),
and PRs restore it. The release is built with the default features, which
every release has; features removed since (such as the `*-experiments` ones
in 0.9) are not used by the driver. The job summary has the per-benchmark
table: release, base and head instructions per operation, the change against
the base and against the release. The workflow always
reports, so it can be a required check, but it only builds and measures when
`concurrency/src`, `rt/src`, `macros/src`, the driver, a Cargo manifest or
lockfile, or the pinned Rust toolchain changed. Release version bumps run the
gate too; they cannot inherit a passing source check without measurement.

```sh
python3 benchmarks/hotpath.py gate                  # HEAD vs merge base with main
python3 benchmarks/hotpath.py gate --base origin/main --head origin/my-branch --threshold 3
python3 benchmarks/hotpath.py gate --features metrics   # both sides with the metrics feature
python3 benchmarks/hotpath.py gate --release v0.8.0   # also the cumulative check, as in CI
```

CI gates the default build. `--features` builds both sides with extra
features, for a change whose cost sits behind one (instrumentation under
`metrics`); run it by hand and quote it in the PR.

Instruction counts miss costs that are not instructions: lock contention,
extra wake-ups and parking, cache-line transfers. A change that moves work
between threads can pass the gate and still be slower, so the wall-clock
check below runs before each release.

**Manual: wall clock, ABBA** (before each release, on a quiet machine).
`hotpath.py abba` alternates base and head on the same cores (base, head,
head, base, ...) and reports the median, the range and the median paired
change of operations per second:

```sh
python3 benchmarks/hotpath.py abba --base origin/main --head <release commit> \
  --cores 12-15 --reps 30 --csv /tmp/hotpath-abba.csv
```

Check `burst` and `rpc` in `benchmarks/run.py` (the baseline driver) the same
way when a change touches the reply path. An earlier 0.8 candidate measured
async burst 37% and the default `request()` 24% slower than main this way;
rerun against the final release commit after performance fixes.

Await-free generated dispatch has behavioral regressions in
`concurrency/tests/immediate_dispatch.rs`: parameter patterns, early returns,
`?`, name/lifetime hygiene, shared receivers and declared context types, lazy
direct calls, opaque macros that await, ignored-field destructor order, and
panics with queued callers. The lifecycle trace suite records and replays a
direct handler's actor-to-actor send so bypassing its actor context is caught.
Both the direct path and the future adapter use the same reply/death protocol.

## Release checklist

Before tagging a release (`gh release create` triggers `release.yaml`, which
publishes to crates.io):

1. CI green on the release PR, including the `client-compat` and `perf-gate`
   checks.
2. A 4-hour [soak](#soak-harness) on fede passes on the release commit; link
   its `summary.txt` in the release PR.
3. Full Lifecycle safety and liveness model checks pass on the release commit,
   on a server with sufficient memory and disk. These are manual gates, like
   the soak, rather than GitHub-hosted jobs: the full safety run took 28,912 s
   (8h02m) on fede, exploring 2,128,345,702 distinct states; a deep liveness
   run exhausted its Java heap during temporal checking. An out-of-memory
   result or a timeout is incomplete verification, never a pass. Record the
   commit, tool version, worker count, resource settings and complete logs in
   the release PR. Run each in isolation, not alongside other large TLC jobs:

   ```sh
   git rev-parse HEAD
   TLC_WORKERS=4 nix run .#check-tla -- --deep --only MCLifecycleDeep \
     > lifecycle-safety.log 2>&1
   TLC_WORKERS=4 nix run .#check-tla -- --deep --only MCLifecycleLiveDeep \
     > lifecycle-liveness.log 2>&1
   ```

   Both commands must exit successfully with TLC's "No error has been found"
   verdict. If liveness exceeds the server's resources, provision more or
   review a bounded decomposition separately; do not remove the property or
   report safety exploration as a liveness result. Weekly CI retains
   `MCLifecycleWideDeep`, while per-PR CI retains `MCLifecycle`,
   `MCLifecycleFence`, `MCLifecycleLive`, trace replay and negative controls.
4. The wall-clock [performance](#performance-gate) A/B against the previous
   release on a quiet machine: no hot-path benchmark more than 5% slower.
   Link the table in the release PR.
5. [Client qualification](#client-qualification) for both clients on the
   release commit (`SPAWNED_REV`), each a PASS: a 24 h paired ethlambda run
   (`PRESET=ethlambda-paired-24h`, the client's port PR against its `main`)
   and a 48 h paired ethrex memory run (`PRESET=ethrex-memory-48h`, heap profiles
   attributed by owner). Link both `SUMMARY.md` files in the release PR. Start
   them by hand; the two runs use different ports and can share a host if the
   disk allows.
6. A 4-hour [release fuzz campaign](#release-fuzz-campaign) on fede at the
   release commit (`fuzz/release-campaign.sh -t 14400 -j 8`), started by hand.
   Every failure it finds is triaged and fixed (framework or oracle) with its
   emitted regression test before tagging; link `summary.txt` and the
   triage in the release PR.

## CI hardening

Batch 1 of the [database-grade testing program](../ROADMAP.md#database-grade-testing-program).

### Reproducing-test rule

Every bug fix ships with a test that fails without the fix: run it against the
unfixed code before pushing, and name it in the PR (the
[PR template](../.github/pull_request_template.md) asks for it). The list in
[Bugs reproduced by these regressions](#bugs-reproduced-by-these-regressions)
follows this rule.

### Bounded waits

A test that awaits an outcome a bug can suppress (a supervisor's `start()`
that never fails, a `join()` or `wait_exit()` whose exit is never published, a
generation that never comes, a reply that never arrives) hangs instead of
failing, and CI then reports a job timeout rather than a test name. Integration
tests wrap those awaits in `within!(..)` (`concurrency/tests/support/deadline.rs`),
which fails with the awaited expression, file and line after 120 s: virtual
time on the simulator, and only reached by a bug on Tokio, since every such wait
is a handshake, never a fixed sleep. Tests on paused Tokio time
(`protocol_timeouts`, `semantics_gaps`) are left alone: paused time
auto-advances while work runs outside Tokio, which could fire the bound early.
Unit tests inside `concurrency/src` that start, call, join or wait on actors
are bounded the same way (`concurrency/src/test_wait.rs`, 120 s):
synchronous tests run their whole body, Tokio runtime and its teardown
included, through `test_wait::bounded`, on a thread named after the test, and
fail with that name if it does not finish; `#[tokio::test]` bodies go
through `test_wait::within`. A panic in the body (an assertion, or a
`#[should_panic]` test's expected panic) is re-raised unchanged.

### Single-CPU runs

The `single-cpu` job in `ci.yml` builds the tests normally, then runs
`spawned-concurrency` with `TOKIO_WORKER_THREADS=1` and the whole workspace,
both under `taskset -c 0`. `TOKIO_WORKER_THREADS` sizes every runtime built
without an explicit worker count (`spawned_rt::tasks::run`, `Runtime::new`,
`#[tokio::test(flavor = "multi_thread")]`). Tests that build runtimes with an
explicit count (`worker_threads = 2`) keep it; `taskset` still confines all of
their workers, dedicated actor threads and blocking-pool threads to one CPU.
Tests that need two allowed CPUs check `affinity::available_cpus()` and skip
with a message (`pinned_shards_preserve_explicit_cpu_placement_and_cross_shard_requests`,
the partial-construction case in `execution_profiles`). Locally on Linux:

```sh
TOKIO_WORKER_THREADS=1 taskset -c 0 cargo test --locked -p spawned-concurrency
taskset -c 0 cargo test --locked --workspace
```

macOS has no `taskset`; `TOKIO_WORKER_THREADS=1` alone exercises the worker
setting but not CPU confinement.

### Supply chain

`deny.toml` configures cargo-deny (advisories, licenses, duplicate versions as
warnings, crates.io as the only source) and `.cargo/audit.toml` configures
cargo-audit; the `supply-chain` CI job runs both. Unmaintained, unsound and
yanked crates fail the job like vulnerabilities. Each accepted
advisory is listed with its path and reason in `deny.toml`; keep both ignore
lists identical and drop entries when the upstream path moves.

```sh
cargo deny --all-features check
cargo audit
```

### Leak tests and LeakSanitizer

`concurrency/tests/leaks.rs` checks, through public APIs, that shutdown
releases what an actor owned:

| Resource | How it is observed |
|---|---|
| Actor state | A `Weak` sentinel held in the actor struct |
| Dedicated actor threads, execution-group workers | A sentinel moved into a thread-local; only the thread-exit destructor releases it |
| Tokio tasks (run loops, timers, monitor waiters) | `num_alive_tasks()` on a dedicated runtime, including demonitor, owner exit and target exit |
| Registry entries | `registry::registered()` after supervisor and system shutdown, and after an owned guard drops |
| User-held handles | `Arc::downgrade` of a `Recipient` (which wraps an `ActorRef`) stored in another actor |
| Supervised generations | One sentinel shared by every generation of every child |

It covers native actors, all three `tasks` backends, supervisors with restarts,
`ActorSystem` groups and parked helpers. An actor reference cycle (A holds B's
`ActorRef` and `Recipient`, B holds A's, plus a link) is released once both stop.
Actors are not reference counted: an unstopped cycle keeps running after every
external handle is dropped, by design, until something stops it
(`unstopped_cycle_keeps_running_until_explicit_stop`).

Framework-internal clones of `ActorRef`/`Context`, link tables and native
monitor waiter threads have no public introspection. The `lsan` job in
`verification.yml` covers them: it runs the lifecycle suites and `leaks.rs`
with `-Zsanitizer=leak` on nightly (same `-Zbuild-std` setup as `tsan`), and
LeakSanitizer reports any allocation unreachable at process exit, such as an
`Arc` cycle between handles.

The linked-delivery callback/subscriber panic regression runs in a bounded
subprocess, so a containment regression cannot abort the test harness. Its
panicking payload destructors raise zero-sized secondary payloads: `dispose_panic`
intentionally forgets those to bound recursive destructor panics, and the test
asserts their Drop is never called. Non-zero-sized secondary payloads deliberately
retain their box allocation (the original boxed `&str` payloads leaked 16 bytes
each). LSan stays enabled in both processes; this test adds no sanitizer
suppression or environment override.

```sh
RUSTFLAGS=-Zsanitizer=leak cargo +nightly test -Zbuild-std \
  --target x86_64-unknown-linux-gnu -p spawned-concurrency --lib --test leaks
```

### Flaky tests

The nightly `flaky-tracking` job (`actor-scenarios.yml`) runs the workspace
five times with cargo-nextest's `flaky` profile (`.config/nextest.toml`: two
retries, JUnit output). `scripts/flaky-report.py` merges the JUnit reports and
fails the job if any test needed a retry or both passed and failed across runs;
a retry never turns a flaky test into a pass. The reports and a summary table
are uploaded as the `flaky-test-reports` artifact. A flaky test is a bug:
reproduce it, fix it under the reproducing-test rule, or file it.

```sh
cargo nextest run --workspace --profile flaky
python3 scripts/flaky-report.py target/nextest/flaky/junit.xml
```

Tests wait on the effect they need, not on the clock. A fixed sleep before an
assertion, or a short timeout used as a latency budget, fails on a loaded
machine even when the code is correct. In unit tests, `test_wait::wait_for`
and `wait_for_async` (`concurrency/src/test_wait.rs`) poll the real condition
with a 10 s bound, and the test then asserts on the value they return; prefer
`join`/`wait_exit` or an explicit release channel when the code under test
offers one. Bounds such as `LIMIT` are hang detectors. A fixed sleep remains
only where a test checks that something does *not* happen (a demonitored
`Down`, an unlinked `Exit`, a duplicate signal): it can let a bug through, but
cannot fail a correct run.
